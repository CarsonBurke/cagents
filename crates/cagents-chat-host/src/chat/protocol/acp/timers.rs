//! What Antigravity will do in a conversation by itself, read from the calls
//! that set it.
//!
//! Its `schedule` tool sets a timer or a repeating job, which the process
//! keeps and doesn't save, so it is gone once the process ends. As recorded
//! from 1.6.4, the call stays `in_progress` for as long as what it set does:
//!
//! - It is `completed`, without any output, once the timer has run or the job
//!   is over, also where `manage_task` or a condition ended it. A job that only
//!   starts a turn reports nothing.
//! - It is `failed` at once, with the reason, where nothing was set.
//! - Stopping the turn has it `failed` without a reason, though a timer can go
//!   on, and is `completed` when that has run.
//!
//! Whatever else such a call reports isn't understood, and counts as if what
//! it set were there for as long as the process is: that costs memory, where
//! the opposite mistake would lose the timer.
use serde_json::Value;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

/// An end within this time of the start isn't believed, unless the timer was
/// as short. An Antigravity that ended the call as soon as its timer is set
/// would report the same. A refusal is believed only within it: a later one
/// may be of the turn, whose timer goes on.
const TOO_SOON: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) struct Timers {
    /// What each call set, by the call. One without an ID never ends.
    set: HashMap<String, Timer>,
    /// Whether the log says that a call wasn't understood.
    told: bool,
}

enum Timer {
    /// Since when, where the call said that it is under way.
    Pending(Option<Instant>),
    Over,
}

impl Timers {
    /// Takes in a `tool_call` or `tool_call_update` of the running process.
    pub fn observe(&mut self, update: &Value, now: Instant) {
        let call = update["toolCallId"].as_str().unwrap_or_default();
        if !self.set.contains_key(call) && !schedules(update) {
            return;
        }
        let timer = self
            .set
            .entry(call.to_owned())
            .or_insert(Timer::Pending(None));
        let output = has_output(update);
        let unclear = match (update["status"].as_str(), &*timer) {
            _ if call.is_empty() => Some("it has no ID"),
            (Some("pending" | "in_progress"), Timer::Pending(Some(_))) | (None, _) => None,
            (Some("pending" | "in_progress"), _) => {
                *timer = Timer::Pending(Some(now));
                None
            }
            (Some("completed" | "failed"), Timer::Over) => None,
            (Some("failed"), Timer::Pending(since)) if output => {
                if since.is_some_and(|since| now.saturating_duration_since(since) >= TOO_SOON) {
                    Some("it failed long after it had started")
                } else {
                    *timer = Timer::Over;
                    None
                }
            }
            // The turn was stopped. The timer may go on.
            (Some("failed"), _) => None,
            (Some("completed"), _) if output => Some("it ended with an output"),
            (Some("completed"), Timer::Pending(None)) => Some("it ended without a start"),
            (Some("completed"), Timer::Pending(Some(since))) => {
                let ran = now.saturating_duration_since(*since);
                let whole = update["rawInput"]["DurationSeconds"]
                    .as_u64()
                    .is_some_and(|seconds| ran >= Duration::from_secs(seconds));
                if whole || ran >= TOO_SOON {
                    *timer = Timer::Over;
                    None
                } else {
                    Some("it ended as soon as it had started")
                }
            }
            (Some(_), _) => Some("its status is unknown"),
        };
        if let Some(why) = unclear
            && !std::mem::replace(&mut self.told, true)
        {
            tracing::warn!(
                why,
                "cannot tell when a timer that Antigravity set is over; its process is kept"
            );
        }
    }

    /// Whether any may still start a turn.
    pub fn pending(&self) -> bool {
        self.set
            .values()
            .any(|timer| matches!(timer, Timer::Pending(_)))
    }
}

/// Whether a call is one that sets a timer, by its name, by the title that
/// says it, or by an argument only such a call takes, should it be renamed.
fn schedules(update: &Value) -> bool {
    let named = |field: &str| {
        update[field].as_str().is_some_and(|name| {
            let name = name.trim().to_ascii_lowercase();
            name.strip_prefix("run ").unwrap_or(&name) == "schedule"
        })
    };
    const ARGUMENTS: [&str; 3] = ["CronExpression", "DurationSeconds", "TimerCondition"];
    let given = |field: &str| match &update[field] {
        Value::Object(input) => ARGUMENTS.iter().any(|name| input.contains_key(*name)),
        Value::String(input) => ARGUMENTS.iter().any(|name| input.contains(name)),
        _ => false,
    };
    named("name") || named("title") || given("rawInput") || given("args")
}

fn has_output(update: &Value) -> bool {
    !update["rawOutput"].is_null()
        || match &update["content"] {
            Value::Null => false,
            Value::Array(parts) => !parts.is_empty(),
            _ => true,
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const MINUTE: Duration = Duration::from_secs(60);

    /// A frame as Antigravity 1.6.4 sends it.
    fn frame(kind: &str, status: &str, input: &Value) -> Value {
        json!({"sessionUpdate": kind, "toolCallId": "a", "name": "schedule", "args": input,
            "status": status, "kind": "other", "title": "Run schedule", "rawInput": input})
    }

    fn timer() -> Value {
        json!({"DurationSeconds": 300, "Prompt": "Look", "TimerCondition": "never"})
    }

    fn job() -> Value {
        json!({"CronExpression": "*/20 * * * *", "MaxIterations": 3, "Prompt": "Look"})
    }

    /// Frames, each with how long after the first it comes.
    fn after(frames: impl IntoIterator<Item = (Duration, Value)>) -> Timers {
        let start = Instant::now();
        let mut timers = Timers::default();
        for (at, frame) in frames {
            timers.observe(&frame, start + at);
        }
        timers
    }

    #[test]
    fn a_timer_is_pending_until_its_call_completes() {
        for input in [timer(), job()] {
            let begun = (Duration::ZERO, frame("tool_call", "in_progress", &input));
            let over = frame("tool_call_update", "completed", &input);
            assert!(after([begun.clone()]).pending());
            let ended = after([begun, (MINUTE, over.clone()), (MINUTE, over)]);
            assert!(!ended.pending() && !ended.told, "{input}");
        }
        let short = json!({"DurationSeconds": 2, "Prompt": "Look"});
        assert!(
            !after([
                (Duration::ZERO, frame("tool_call", "in_progress", &short)),
                (
                    Duration::from_secs(2),
                    frame("tool_call_update", "completed", &short)
                ),
            ])
            .pending()
        );
    }

    /// The call is reported as failed as the turn is stopped, and as completed
    /// once the timer has run.
    #[test]
    fn a_timer_outlasts_the_turn_that_was_stopped() {
        let begun = (Duration::ZERO, frame("tool_call", "in_progress", &timer()));
        let stopped = (
            MINUTE,
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "a", "name": "schedule",
                "status": "failed", "title": "Run schedule"}),
        );
        let ran = (MINUTE * 5, frame("tool_call_update", "completed", &timer()));
        assert!(after([begun.clone(), stopped.clone()]).pending());
        assert!(!after([begun, stopped, ran]).pending());
    }

    #[test]
    fn what_was_refused_is_not_pending() {
        let input = json!({"CronExpression": "nonsense", "Prompt": "Look"});
        let begun = (Duration::ZERO, frame("tool_call", "in_progress", &input));
        for kind in ["tool_call", "tool_call_update"] {
            let mut refused = frame(kind, "failed", &input);
            refused["rawOutput"] = json!("invalid CronExpression \"nonsense\"");
            let refused = (Duration::ZERO, refused);
            assert!(!after([refused.clone()]).pending());
            assert!(!after([begun.clone(), refused]).pending());
        }
    }

    #[test]
    fn other_calls_set_nothing() {
        for (name, input) in [
            ("run_command", json!({"CommandLine": "schedule"})),
            (
                "manage_task",
                json!({"Action": "kill", "TaskId": "x/task-1"}),
            ),
        ] {
            let mut other = frame("tool_call", "in_progress", &input);
            other["name"] = json!(name);
            other["title"] = json!(format!("Run {name}"));
            assert!(!after([(Duration::ZERO, other)]).pending());
        }
    }

    /// Nothing that differs from what was recorded ends a timer.
    #[test]
    fn a_call_that_is_not_understood_keeps_the_process() {
        let change = |mut frame: Value, field: &str, value: Value| {
            frame[field] = value;
            frame
        };
        let text = json!([{"type": "content", "content": {"type": "text", "text": "Set."}}]);
        for input in [timer(), job()] {
            let begun = frame("tool_call", "in_progress", &input);
            let over = frame("tool_call_update", "completed", &input);
            for (at, ending) in [
                // It says something, so it may be that the timer is set.
                (MINUTE, change(over.clone(), "content", text.clone())),
                (MINUTE, change(over.clone(), "rawOutput", json!("Set."))),
                (MINUTE, change(over.clone(), "rawOutput", json!({"id": 1}))),
                (MINUTE, change(over.clone(), "content", json!("Set."))),
                (Duration::ZERO, over.clone()),
                (
                    MINUTE,
                    change(
                        change(over.clone(), "status", json!("failed")),
                        "rawOutput",
                        json!("The turn was stopped."),
                    ),
                ),
                (MINUTE, change(over.clone(), "status", json!("cancelled"))),
                (MINUTE, change(over.clone(), "status", json!("done"))),
            ] {
                let timers = after([(Duration::ZERO, begun.clone()), (at, ending.clone())]);
                assert!(timers.pending() && timers.told, "{ending}");
            }
            // A later end that is understood is one.
            let unclear = change(over.clone(), "rawOutput", json!("Set."));
            assert!(
                !after([
                    (Duration::ZERO, begun.clone()),
                    (MINUTE, unclear),
                    (MINUTE * 2, over.clone()),
                ])
                .pending()
            );
            // It ends without a start, and under an ID nobody can tell.
            assert!(after([(MINUTE, over.clone())]).pending());
            for id in [Value::Null, json!(""), json!(7)] {
                let unnamed = [begun.clone(), over.clone()]
                    .map(|frame| change(frame, "toolCallId", id.clone()));
                let timers = after(unnamed.map(|frame| (MINUTE, frame)));
                assert!(timers.pending() && timers.told, "{id}");
            }
            // Another ID ends nothing.
            let other = change(over.clone(), "toolCallId", json!("b"));
            assert!(after([(Duration::ZERO, begun.clone()), (MINUTE, other)]).pending());
            // A status that isn't text, or none, says nothing.
            for status in [Value::Null, json!(7)] {
                let silent = change(over.clone(), "status", status);
                assert!(after([(Duration::ZERO, begun.clone()), (MINUTE, silent)]).pending());
            }
            // It is known by any of its name, its title and its arguments.
            let nameless = change(begun.clone(), "name", Value::Null);
            assert!(after([(MINUTE, nameless.clone())]).pending());
            let renamed = change(
                change(begun.clone(), "name", json!("set_timer")),
                "title",
                json!("Set a timer"),
            );
            assert!(after([(MINUTE, renamed)]).pending());
            let bare = change(
                change(begun, "rawInput", json!("CronExpression")),
                "args",
                Value::Null,
            );
            assert!(after([(MINUTE, bare)]).pending());
        }
    }
}
