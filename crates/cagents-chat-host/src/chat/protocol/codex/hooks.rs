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
    /// Whether the running turn may have taken its first message from the
    /// queue: nothing here was sent for it, and no listing since it started
    /// says whether one left. Codex also starts turns of its own.
    unsettled: bool,
    /// Refusals told while that was so, until a listing says whose they are.
    held: Vec<Refusal>,
    /// What the turn those came from was given, where it has ended.
    ended: Option<Vec<Submission>>,
    /// Whether the message whose hooks run now was refused. Several hooks can
    /// refuse one.
    refused: bool,
}

struct Submission {
    /// The `clientUserMessageId` Codex records it under.
    client: String,
    /// The request that carried it, until Codex answers.
    request: Option<String>,
    /// What the person wrote, or `None` for another agent's message.
    input: Option<Vec<Value>>,
}

/// A hook's refusal of a message.
struct Refusal {
    turn: String,
    reasons: String,
    /// Whether it is the first of its message's hooks to refuse it.
    first: bool,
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
                input: Some(array(entry, "input")?.clone()),
            },
        })
    }
}

impl Submissions {
    /// `input` is what the person wrote, or `None` for another agent's
    /// message.
    pub(super) fn sent(&mut self, client: String, request: String, input: Option<Vec<Value>>) {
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
        let waiting = self.queued.len();
        self.queued
            .retain(|queued| queued.submission.client != client);
        if self.queued.len() < waiting {
            self.unsettled = false;
        }
    }

    /// Codex's whole queue, as it stands now.
    pub(super) fn listed(&mut self, listing: Vec<Queued>) {
        let mut gone = std::mem::replace(&mut self.queued, listing)
            .into_iter()
            .filter(|old| !self.queued.iter().any(|queued| queued.id == old.id))
            .map(|old| old.submission)
            .collect::<Vec<_>>();
        if std::mem::take(&mut self.unsettled) && !gone.is_empty() {
            // The turn's first message, ahead of any sent into it since.
            let first = gone.remove(0);
            self.ended
                .as_mut()
                .unwrap_or(&mut self.taken)
                .insert(0, first);
        }
        self.departed.append(&mut gone);
    }

    pub(super) fn removed(&mut self, id: &str) {
        self.queued.retain(|queued| queued.id != id);
    }

    pub(super) fn starting(&mut self, id: String) {
        self.starting = Some(id);
    }

    pub(super) fn turn_started(&mut self) {
        let asked = self.starting.take();
        let mut departed = std::mem::take(&mut self.departed);
        self.unsettled = false;
        if !self.taken.is_empty() {
            return;
        }
        let asked = asked.and_then(|id| self.queued.iter().position(|queued| queued.id == id));
        if !departed.is_empty() {
            self.taken.push(departed.remove(0));
        } else if let Some(at) = asked {
            self.taken.push(self.queued.remove(at).submission);
        } else {
            self.unsettled = !self.queued.is_empty();
        }
    }

    pub(super) fn turn_ended(&mut self) {
        let taken = std::mem::take(&mut self.taken);
        self.departed.clear();
        if self.held.is_empty() {
            self.unsettled = false;
        } else {
            self.ended.get_or_insert(taken);
        }
    }

    /// A message's hooks all start before any of them ends.
    fn hooks_started(&mut self) {
        self.refused = false;
    }

    /// The refusals that can be told now, each with the message it is of
    /// where that is known and not yet shown.
    fn settled(&mut self) -> Vec<(Refusal, Option<Submission>)> {
        if self.unsettled {
            return Vec::new();
        }
        self.told(false)
    }

    /// The refusals held, told without the queue's word. The turn's first
    /// message may be one that left the queue, so it is left unnamed rather
    /// than taken for one sent after it. With none held, a later refusal
    /// asks the queue again.
    fn unlisted(&mut self) -> Vec<(Refusal, Option<Submission>)> {
        if self.held.is_empty() {
            return Vec::new();
        }
        let unnamed = std::mem::take(&mut self.unsettled);
        self.told(unnamed)
    }

    fn told(&mut self, mut unnamed: bool) -> Vec<(Refusal, Option<Submission>)> {
        let taken = self.ended.as_mut().unwrap_or(&mut self.taken);
        let told = std::mem::take(&mut self.held)
            .into_iter()
            .map(|refusal| {
                let named = refusal.first && !std::mem::take(&mut unnamed);
                let message = (named && !taken.is_empty()).then(|| taken.remove(0));
                (refusal, message)
            })
            .collect();
        self.ended = None;
        told
    }
}

const MESSAGE_BLOCKED: &str = "A hook blocked this message";

fn sentence(refused: &str, reasons: &str) -> Event {
    session_notice(if reasons.is_empty() {
        format!("{refused}.")
    } else {
        format!("{refused}: {reasons}")
    })
}

/// How a turn's hook refused, as a sentence before its reason.
fn refusal(event: &str, status: &str) -> Option<&'static str> {
    Some(match (event, status) {
        ("userPromptSubmit", "blocked" | "stopped") => MESSAGE_BLOCKED,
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
        if event != "userPromptSubmit" {
            step.events.push(sentence(refused, &reasons));
            return Ok(());
        }
        let first = !std::mem::replace(&mut self.submissions.refused, true);
        self.submissions.held.push(Refusal {
            turn: params["turnId"].as_str().unwrap_or("hook").to_owned(),
            reasons,
            first,
        });
        if self.submissions.unsettled {
            if self.queue_available {
                return self.read_queue(step);
            }
            return self.queue_unlisted(step);
        }
        self.tell_blocked_messages(step)
    }

    /// Nothing will say what left the queue: its listing failed, or the
    /// thread closed.
    pub(super) fn queue_unlisted(&mut self, step: &mut Step) -> Result<(), String> {
        let told = self.submissions.unlisted();
        blocked_messages(told, step)
    }

    pub(super) fn tell_blocked_messages(&mut self, step: &mut Step) -> Result<(), String> {
        let told = self.submissions.settled();
        blocked_messages(told, step)
    }
}

/// Codex keeps nothing of a message a hook blocked, so the text the person
/// wrote is shown from what was sent.
fn blocked_messages(
    told: Vec<(Refusal, Option<Submission>)>,
    step: &mut Step,
) -> Result<(), String> {
    for (refusal, message) in told {
        let mut blocked = MESSAGE_BLOCKED;
        match message.map(|message| message.input) {
            Some(Some(input)) => {
                let message = json!({
                    "type": "userMessage",
                    "id": format!("blocked-{}", uuid::Uuid::new_v4()),
                    "content": input,
                });
                step.events.extend(
                    parse_item(&message, true, &refusal.turn)?
                        .into_iter()
                        .map(Event::Item),
                );
            }
            Some(None) => blocked = "A hook blocked a message from another agent",
            None => {}
        }
        step.events.push(sentence(blocked, &refusal.reasons));
    }
    Ok(())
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
    fn another_agents_message_is_not_taken_for_the_persons() {
        let mut codex = adapter();
        send(&mut codex, "first", PromptMode::Send);
        turn(&mut codex, "turn/started");
        assert_eq!(blocked(&mut codex).as_deref(), Some("first"));
        codex
            .courier_steer(Command::Prompt {
                text: "from a peer".into(),
                attachments: Vec::new(),
                mode: PromptMode::Steer,
            })
            .unwrap();
        send(&mut codex, "mine", PromptMode::Steer);
        started(&mut codex);
        assert_eq!(
            hook(&mut codex, "userPromptSubmit", "blocked", json!([])),
            [(
                Role::System,
                "A hook blocked a message from another agent.".into()
            )]
        );
        assert_eq!(blocked(&mut codex).as_deref(), Some("mine"));
    }

    fn queued(id: &str) -> Value {
        json!({"id":id,"clientUserMessageId":format!("client-{id}"),
            "input":[{"type":"text","text":id}]})
    }

    fn list(codex: &mut Codex, entries: Value) -> Vec<String> {
        let mut step = Step::default();
        codex
            .queue_page(&json!({"data":entries}), &mut step)
            .unwrap();
        texts(step)
    }

    fn texts(step: Step) -> Vec<String> {
        step.events
            .into_iter()
            .filter_map(|event| match event {
                Event::Item(Item {
                    content: ItemContent::Text { text, .. },
                    ..
                }) => Some(text),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_blocked_message_from_the_queue_is_shown() {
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

    /// Codex starts turns of its own, so a turn nothing was sent for need
    /// not have taken what heads the queue.
    #[test]
    fn a_refusal_waits_for_the_queue_to_say_whose_it_is() {
        for (left, expected) in [(json!([queued("one")]), "steered"), (json!([]), "one")] {
            for ended in [false, true] {
                let mut codex = adapter();
                codex.queue_available = true;
                list(&mut codex, json!([queued("one")]));
                turn(&mut codex, "turn/started");
                send(&mut codex, "steered", PromptMode::Steer);
                started(&mut codex);
                assert!(hook(&mut codex, "userPromptSubmit", "blocked", json!([])).is_empty());
                if ended {
                    codex.submissions.turn_ended();
                }
                assert_eq!(
                    list(&mut codex, left.clone()),
                    [expected, "A hook blocked this message."]
                );
            }
        }
    }

    /// The first message refused may be one the queue would have named, so
    /// the one steered after it is not shown in its place.
    #[test]
    fn a_failed_listing_blames_no_message_it_cannot_name() {
        let mut codex = adapter();
        codex.queue_available = true;
        list(&mut codex, json!([queued("one")]));
        turn(&mut codex, "turn/started");
        send(&mut codex, "steered", PromptMode::Steer);
        let failed = |codex: &mut Codex| {
            let mut step = Step::default();
            codex.queue_unlisted(&mut step).unwrap();
            texts(step)
        };
        // One that fails before the refusal leaves it to ask again.
        assert!(failed(&mut codex).is_empty());
        started(&mut codex);
        assert!(hook(&mut codex, "userPromptSubmit", "blocked", json!([])).is_empty());
        assert_eq!(failed(&mut codex), ["A hook blocked this message."]);
        assert_eq!(blocked(&mut codex).as_deref(), Some("steered"));
    }

    #[test]
    fn a_thread_closing_still_says_what_was_refused() {
        let mut codex = adapter();
        codex.queue_available = true;
        list(&mut codex, json!([queued("one")]));
        turn(&mut codex, "turn/started");
        started(&mut codex);
        assert!(hook(&mut codex, "userPromptSubmit", "blocked", json!([])).is_empty());
        let closed = codex
            .receive(json!({"method":"thread/closed","params":{"threadId":"thread-exact"}}))
            .unwrap();
        assert!(texts(closed).contains(&"A hook blocked this message.".to_owned()));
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
