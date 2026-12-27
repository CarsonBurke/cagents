//! What Antigravity will do in a conversation by itself, read from the calls
//! that set it.
//!
//! Its `schedule` tool sets a timer (`DurationSeconds`) or a repeating job
//! (`CronExpression`), and the call ends once that is set. The process keeps
//! both as tasks and saves neither, so they are gone once it ends. The
//! call's output names the task, as `<conversation>/task-<number>`, which
//! `manage_task` ends by that name.
use crate::chat::schedule::LAPSE_MS;
use serde_json::Value;
use std::collections::HashMap;

const SCHEDULE: &str = "schedule";
const MANAGE: &str = "manage_task";

#[derive(Default)]
pub(super) struct Timers {
    /// By the call that set each.
    set: HashMap<String, Timer>,
    /// The tasks that calls not finished yet are to end, by call.
    ending: HashMap<String, String>,
}

struct Timer {
    task: Option<String>,
    /// When it can start a turn no more, in Unix milliseconds. None as long
    /// as nothing says when: a job repeats until it or its process ends.
    until: Option<u64>,
}

impl Timers {
    /// Takes in a `tool_call` or `tool_call_update` of the running process.
    /// What a frame leaves out keeps the process running, never the reverse.
    pub fn observe(&mut self, update: &Value, now: u64) {
        let Some(call) = update["toolCallId"].as_str().filter(|id| !id.is_empty()) else {
            return;
        };
        let name = update["name"].as_str();
        let (input, status) = (&update["rawInput"], update["status"].as_str());
        if name == Some(SCHEDULE) || self.set.contains_key(call) {
            if status == Some("failed") {
                self.set.remove(call);
                return;
            }
            self.set
                .retain(|_, timer| timer.until.is_none_or(|until| until > now));
            let timer = self.set.entry(call.to_owned()).or_insert(Timer {
                task: None,
                until: None,
            });
            if input["CronExpression"]
                .as_str()
                .is_none_or(|cron| cron.trim().is_empty())
                && let Some(seconds) = seconds(&input["DurationSeconds"])
            {
                timer.until = Some(
                    now.saturating_add(seconds.saturating_mul(1000))
                        .saturating_add(LAPSE_MS),
                );
            }
            if let Some(task) =
                named_task(&update["content"]).or_else(|| named_task(&update["rawOutput"]))
            {
                timer.task = Some(task);
            }
        } else if name == Some(MANAGE) || self.ending.contains_key(call) {
            if input["Action"] == "kill"
                && let Some(task) = input["TaskId"].as_str()
            {
                self.ending.insert(call.to_owned(), task.to_owned());
            }
            if matches!(status, Some("completed" | "failed"))
                && let Some(task) = self.ending.remove(call)
                && status == Some("completed")
            {
                self.set
                    .retain(|_, timer| timer.task.as_ref() != Some(&task));
            }
        }
    }

    /// Whether any may still start a turn at `now`.
    pub fn pending(&self, now: u64) -> bool {
        self.set
            .values()
            .any(|timer| timer.until.is_none_or(|until| until > now))
    }
}

/// The model writes this as a number or as text.
fn seconds(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.trim().parse().ok())
}

/// The one task that `told`, a call's output, names in full. An output that
/// names several doesn't say which of them the call set.
fn named_task(told: &Value) -> Option<String> {
    fn collect(told: &Value, found: &mut Vec<String>) {
        match told {
            Value::String(text) => found.extend(
                text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '/')))
                    .filter(|word| {
                        word.split_once("/task-").is_some_and(|(owner, number)| {
                            uuid::Uuid::try_parse(owner).is_ok()
                                && !number.is_empty()
                                && number.bytes().all(|byte| byte.is_ascii_digit())
                        })
                    })
                    .map(str::to_owned),
            ),
            Value::Array(values) => values.iter().for_each(|value| collect(value, found)),
            Value::Object(fields) => fields.values().for_each(|value| collect(value, found)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    collect(told, &mut found);
    found.dedup();
    let task = found.pop()?;
    found.is_empty().then_some(task)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: u64 = 1_700_000_000_000;
    const TASK: &str = "98608bab-5eb6-4cf5-8f9b-46019bf29df7/task-12";

    fn call(id: &str, name: &str, input: Value) -> Value {
        json!({"sessionUpdate": "tool_call", "toolCallId": id, "name": name,
            "status": "pending", "rawInput": input})
    }

    fn ended(id: &str, status: &str, text: &str) -> Value {
        json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status,
            "content": [{"type": "content", "content": {"type": "text", "text": text}}]})
    }

    #[test]
    fn a_timer_is_pending_until_it_must_have_run() {
        for duration in [json!(600), json!("600")] {
            let mut timers = Timers::default();
            assert!(!timers.pending(NOW));
            timers.observe(
                &call(
                    "a",
                    "schedule",
                    json!({"DurationSeconds": duration, "Prompt": "Look"}),
                ),
                NOW,
            );
            timers.observe(&ended("a", "completed", "Set."), NOW);
            let due = NOW + 600_000;
            assert!(timers.pending(due + LAPSE_MS - 1));
            assert!(!timers.pending(due + LAPSE_MS));
        }
    }

    #[test]
    fn a_job_is_pending_until_it_is_ended_by_name() {
        let set = |input: Value, output: &str| {
            let mut timers = Timers::default();
            timers.observe(&call("a", "schedule", input), NOW);
            timers.observe(&ended("a", "completed", output), NOW);
            timers
        };
        let kill = |timers: &mut Timers, task: &str, status: &str| {
            timers.observe(
                &call(
                    "b",
                    "manage_task",
                    json!({"Action": "kill", "TaskId": task}),
                ),
                NOW,
            );
            timers.observe(&ended("b", status, "Done."), NOW);
        };
        let cron = json!({"CronExpression": "*/20 * * * *", "Prompt": "Look"});
        let output = format!("Started {TASK}. Its log is file:///x/tasks/task-12.log");

        let mut timers = set(cron.clone(), &output);
        assert!(timers.pending(u64::MAX));
        // Another task, one that didn't end, and one only looked at.
        kill(
            &mut timers,
            "98608bab-5eb6-4cf5-8f9b-46019bf29df7/task-1",
            "completed",
        );
        kill(&mut timers, TASK, "failed");
        timers.observe(
            &call(
                "c",
                "manage_task",
                json!({"Action": "status", "TaskId": TASK}),
            ),
            NOW,
        );
        timers.observe(&ended("c", "completed", "Running."), NOW);
        assert!(timers.pending(u64::MAX));
        kill(&mut timers, TASK, "completed");
        assert!(!timers.pending(NOW));

        // Nothing says which task this one is, or when that one runs.
        let mut unnamed = set(cron, "Started.");
        kill(&mut unnamed, TASK, "completed");
        assert!(unnamed.pending(u64::MAX));
        assert!(set(json!({"Prompt": "Look"}), &output).pending(u64::MAX));
    }

    #[test]
    fn what_was_not_set_is_not_pending() {
        let mut timers = Timers::default();
        timers.observe(
            &call("a", "schedule", json!({"CronExpression": "nonsense"})),
            NOW,
        );
        timers.observe(&ended("a", "failed", "Not a cron expression."), NOW);
        timers.observe(
            &call("b", "run_command", json!({"DurationSeconds": 5})),
            NOW,
        );
        assert!(!timers.pending(NOW));
    }
}
