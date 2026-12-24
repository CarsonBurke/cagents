//! What a person's Codex hooks did that the conversation would not show.
//!
//! Hooks run around a turn, and Codex reports each in a notification of its
//! own rather than as an item. Most did their work quietly, and need no row.
//! One that refused something does: Codex drops a message a hook blocked
//! without recording it, and starts no item for a tool call one blocked, so
//! neither would leave a trace.
use super::*;

/// The messages handed to Codex that it has not yet recorded as items, so one
/// that a hook refuses can still be shown. Codex takes a turn's messages in
/// order and runs their hooks one message at a time.
#[derive(Default)]
pub(super) struct Submissions {
    /// What the running turn was given, oldest first.
    taken: Vec<Submission>,
    /// What Codex's queue holds, in its order.
    queued: Vec<Queued>,
    /// What left the queue unasked, for a turn not yet seen to start.
    departed: Vec<Submission>,
    /// The queued message asked to start next.
    starting: Option<String>,
    /// Whether the message whose hooks run now was refused. Several hooks can
    /// refuse one.
    refused: bool,
}

struct Submission {
    /// The `clientUserMessageId` Codex records it under.
    client: String,
    /// The request that carried it, until Codex answers.
    request: Option<String>,
    input: Vec<Value>,
}

pub(super) struct Queued {
    id: String,
    submission: Submission,
}

impl Queued {
    pub(super) fn read(entry: &Value) -> Result<Self, String> {
        Ok(Self {
            id: string(entry, "id")?.to_owned(),
            submission: Submission {
                client: entry["clientUserMessageId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                request: None,
                input: array(entry, "input")?.clone(),
            },
        })
    }
}

impl Submissions {
    pub(super) fn sent(&mut self, client: String, request: String, input: Vec<Value>) {
        self.taken.push(Submission {
            client,
            request: Some(request),
            input,
        });
    }

    /// The request `request` carries its message under another ID.
    pub(super) fn renamed(&mut self, request: &str, client: &str) {
        for sent in &mut self.taken {
            if sent.request.as_deref() == Some(request) {
                client.clone_into(&mut sent.client);
            }
        }
    }

    /// Codex turned the request itself down, which its own error says.
    pub(super) fn turned_down(&mut self, request: &str) {
        self.taken
            .retain(|sent| sent.request.as_deref() != Some(request));
    }

    pub(super) fn recorded(&mut self, item: &Value) {
        let Some(client) = item["clientId"].as_str() else {
            return;
        };
        self.taken.retain(|sent| sent.client != client);
        self.departed.retain(|sent| sent.client != client);
        self.queued
            .retain(|queued| queued.submission.client != client);
    }

    pub(super) fn listed(&mut self, listing: Vec<Queued>) {
        for gone in std::mem::replace(&mut self.queued, listing) {
            if !self.queued.iter().any(|queued| queued.id == gone.id) {
                self.departed.push(gone.submission);
            }
        }
    }

    pub(super) fn removed(&mut self, id: &str) {
        self.queued.retain(|queued| queued.id != id);
    }

    pub(super) fn starting(&mut self, id: String) {
        self.starting = Some(id);
    }

    /// A turn began. One nothing here was sent for took its message from the
    /// queue, whose listing may or may not say so yet.
    pub(super) fn turn_started(&mut self) {
        let asked = self.starting.take();
        let mut departed = std::mem::take(&mut self.departed);
        if !self.taken.is_empty() {
            return;
        }
        if !departed.is_empty() {
            self.taken.push(departed.remove(0));
            return;
        }
        let at = match asked {
            Some(id) => self.queued.iter().position(|queued| queued.id == id),
            None => (!self.queued.is_empty()).then_some(0),
        };
        if let Some(at) = at {
            self.taken.push(self.queued.remove(at).submission);
        }
    }

    pub(super) fn turn_ended(&mut self) {
        self.taken.clear();
        self.departed.clear();
    }

    /// A message's hooks all start before any of them ends.
    fn hooks_started(&mut self) {
        self.refused = false;
    }

    /// What the person wrote, the first time a hook refuses it.
    fn refuse(&mut self) -> Option<Vec<Value>> {
        if std::mem::replace(&mut self.refused, true) || self.taken.is_empty() {
            return None;
        }
        Some(self.taken.remove(0).input)
    }
}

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
    pub(super) fn hook_started(&mut self, params: &Value) {
        if params["run"]["eventName"] == "userPromptSubmit" {
            self.submissions.hooks_started();
        }
    }

    pub(super) fn hook_completed(&mut self, params: &Value, step: &mut Step) -> Result<(), String> {
        let run = &params["run"];
        let event = run["eventName"].as_str().unwrap_or_default();
        let Some(refused) = refusal(event, run["status"].as_str().unwrap_or_default()) else {
            return Ok(());
        };
        if event == "userPromptSubmit"
            && let Some(input) = self.submissions.refuse()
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

    fn send(adapter: &mut Codex, text: &str, mode: PromptMode) -> Value {
        adapter
            .command(Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode,
            })
            .unwrap()
            .writes
            .remove(0)
    }

    fn started(adapter: &mut Codex) {
        adapter
            .receive(json!({"method":"hook/started","params":{
                "threadId":"thread-exact","turnId":"turn-1",
                "run":{"id":"run","eventName":"userPromptSubmit","status":"running","entries":[]},
            }}))
            .unwrap();
    }

    fn turn(adapter: &mut Codex, method: &str) {
        adapter
            .receive(json!({"method":method,"params":{"threadId":"thread-exact",
                "turn":{"id":"turn-1","status":"inProgress","items":[]}}}))
            .unwrap();
    }

    fn recorded(adapter: &mut Codex, request: &Value) {
        let params = &request["params"];
        adapter
            .receive(json!({"method":"item/completed","params":{
                "threadId":"thread-exact","turnId":"turn-1",
                "item":{"type":"userMessage","id":"u1","clientId":params["clientUserMessageId"],
                    "content":params["input"]},
            }}))
            .unwrap();
    }

    /// The message shown when a hook blocks the one whose hooks run now.
    fn blocked(adapter: &mut Codex) -> Option<String> {
        started(adapter);
        let mut rows = hook(adapter, "userPromptSubmit", "blocked", json!([]));
        assert_eq!(
            rows.pop(),
            Some((Role::System, "A hook blocked this message.".into()))
        );
        rows.pop().map(|(role, text)| {
            assert_eq!(role, Role::User);
            text
        })
    }

    #[test]
    fn a_message_a_hook_blocked_stays_with_its_reason() {
        let mut codex = adapter();
        send(&mut codex, "ship it", PromptMode::Send);
        started(&mut codex);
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
    fn a_blocked_message_is_told_from_the_others_of_its_turn() {
        let mut codex = adapter();
        send(&mut codex, "first", PromptMode::Send);
        turn(&mut codex, "turn/started");
        let second = send(&mut codex, "second", PromptMode::Steer);
        let refused = send(&mut codex, "refused", PromptMode::Steer);
        let third = send(&mut codex, "third", PromptMode::Steer);
        codex
            .receive(json!({"id":refused["id"],"error":{"code":-32600,"message":"No"}}))
            .unwrap();
        // Two hooks refuse the first.
        assert_eq!(blocked(&mut codex).as_deref(), Some("first"));
        assert_eq!(
            hook(&mut codex, "userPromptSubmit", "blocked", json!([])).len(),
            1
        );
        started(&mut codex);
        recorded(&mut codex, &second);
        assert_eq!(blocked(&mut codex).as_deref(), Some("third"));
        assert_ne!(
            second["params"]["clientUserMessageId"],
            third["params"]["clientUserMessageId"]
        );
        assert_eq!(blocked(&mut codex), None);
    }

    #[test]
    fn a_blocked_message_from_the_queue_is_shown() {
        let queued = |id: &str| {
            json!({"id":id,"clientUserMessageId":format!("client-{id}"),
                "input":[{"type":"text","text":id}]})
        };
        let list = |codex: &mut Codex, entries: Value| {
            let mut step = Step::default();
            codex
                .queue_page(&json!({"data":entries}), &mut step)
                .unwrap();
        };
        // The listing without it can come before the turn or after it.
        for listed_first in [true, false] {
            let mut codex = adapter();
            list(&mut codex, json!([queued("one"), queued("two")]));
            if listed_first {
                list(&mut codex, json!([queued("two")]));
            }
            turn(&mut codex, "turn/started");
            if !listed_first {
                list(&mut codex, json!([queued("two")]));
            }
            send(&mut codex, "steered", PromptMode::Steer);
            assert_eq!(blocked(&mut codex).as_deref(), Some("one"));
            assert_eq!(blocked(&mut codex).as_deref(), Some("steered"));
            assert_eq!(blocked(&mut codex), None);
        }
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
