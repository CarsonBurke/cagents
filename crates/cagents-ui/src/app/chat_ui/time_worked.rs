//! How long the agent worked on an exchange, for the line it folds under.
//!
//! The phone counts it by the same rule, `timeWorked` in
//! `mobile/shared/src/commonMain/kotlin/dev/cagents/mobile/client/TimeWorked.kt`,
//! and the cases in `crates/mobile-api/fixtures/worked-time.json` hold both
//! to it.

use super::{tool_title, turn, view};
use crate::chat::{self, DeliveryKind, Item, ItemContent, Phase, Role};

/// What an item says of whether the agent was at work.
enum Part {
    /// A step, a thought or narration: the agent is at work.
    Work,
    /// Words or a picture for the reader. The agent's turn has ended with
    /// them unless more work follows.
    Answer,
    /// A question to the reader, whose answer the agent waited for.
    Question,
    /// The notice that the turn was stopped, or that it failed.
    Stop,
    /// What sets an agent whose turn has ended to work again.
    Wake,
    /// The reader's message into work under way.
    Steer,
    /// Says nothing of it.
    Aside,
}

impl Part {
    fn of(item: &Item) -> Self {
        match &item.content {
            ItemContent::Delivery {
                kind,
                from,
                summary,
                body,
                ..
            } => {
                if chat::is_stopped_notice(&item.content) {
                    // A reply cut short for the reader's next message goes on
                    // with it.
                    return if summary == chat::CUT_SHORT_NOTICE {
                        Self::Aside
                    } else {
                        Self::Stop
                    };
                }
                if item.role == Role::User {
                    return Self::Wake;
                }
                match kind {
                    DeliveryKind::Message | DeliveryKind::Report => Self::Wake,
                    DeliveryKind::Notice if from.starts_with("provider-error:") => Self::Stop,
                    // Oh My Pi's jobs and helpers, which end with a notice
                    // where they have nothing to report.
                    DeliveryKind::Notice
                        if turn::command_outcome(summary).is_some()
                            || body.is_empty()
                                && view::delivery_report_outcome(from, summary).is_some() =>
                    {
                        Self::Wake
                    }
                    DeliveryKind::Notice => Self::Aside,
                }
            }
            ItemContent::Tool { name, .. } if tool_title::asks_the_reader(name) => Self::Question,
            content if content.is_step() => Self::Work,
            _ if item.role == Role::System => Self::Aside,
            _ if item.role == Role::User => Self::Steer,
            ItemContent::Text { thinking: true, .. } => Self::Work,
            ItemContent::Text { text, .. } if text.trim().is_empty() => Self::Aside,
            ItemContent::Text {
                phase: Phase::Final,
                ..
            }
            | ItemContent::Image { .. } => Self::Answer,
            _ => Self::Work,
        }
    }
}

/// How long the agent worked on an exchange: from the prompt, the first of
/// `items`, to its `answer`, which comes after them all, or to the last of
/// the work where there is none.
///
/// Each wait is left out: between the agent's turn ending, by its own words,
/// a stop or a failure, and something else setting it to work again, and
/// while it had a question for the reader. `None` where a stamp that takes is
/// missing, rather than a time that counts a wait as work or leaves work out.
pub(super) fn time_worked<'i>(
    items: impl IntoIterator<Item = &'i Item>,
    answer: Option<&Item>,
) -> Option<u64> {
    let start = |item: &Item| item.started_at.or(item.at);
    let mut items = items.into_iter();
    let mut worked = 0;
    // When this stretch of work began, and the latest anyone heard of it.
    let mut began = start(items.next()?)?;
    let mut latest = None;
    // The waits for an answer in this stretch.
    let mut asked = Vec::new();
    // Set once the agent's turn has ended, to when it did where that is known.
    let mut ended: Option<Option<u64>> = None;
    for item in items {
        match Part::of(item) {
            Part::Work => {
                ended = None;
                latest = latest.max(item.at);
            }
            Part::Answer => {
                ended = Some(item.at);
                latest = latest.max(item.at);
            }
            Part::Question => {
                ended = None;
                if let Some(answered) = item.at {
                    // One read back from history says only when it was
                    // answered. It was asked once the work before it was done.
                    let asked_at = item.started_at.or(latest).unwrap_or(began);
                    asked.push((asked_at, answered));
                }
                latest = latest.max(item.at);
            }
            Part::Stop => ended = Some(item.at.or(ended.flatten()).or(latest)),
            Part::Wake => {
                if let Some(ended) = ended.take() {
                    let ended = ended?;
                    worked += less_waits(began, ended, &mut asked);
                    // What was queued for the agent can be older than its
                    // last words.
                    began = start(item)?.max(ended);
                    latest = Some(began);
                }
            }
            Part::Steer => ended = None,
            Part::Aside => {}
        }
    }
    let ended = match answer {
        Some(answer) => start(answer),
        None => ended.flatten().or(latest),
    }?;
    Some(worked + less_waits(began, ended, &mut asked))
}

/// The time from `began` to `ended` outside `waits`, which can overlap, and
/// which this takes.
fn less_waits(began: u64, ended: u64, waits: &mut Vec<(u64, u64)>) -> u64 {
    waits.sort_unstable();
    let mut worked = 0;
    let mut from = began;
    for (start, end) in waits.drain(..) {
        worked += start.min(ended).saturating_sub(from);
        from = from.max(end);
    }
    worked + ended.saturating_sub(from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{CommandAction, ToolStatus};
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Case {
        name: String,
        items: Vec<Said>,
        /// Whether the last of the items is the answer, which the time runs to.
        answered: bool,
        worked: Option<u64>,
    }

    /// An item, by what it `is`, and when it started and was last heard of.
    #[derive(Deserialize)]
    struct Said {
        is: String,
        start: Option<u64>,
        at: Option<u64>,
    }

    impl Said {
        fn item(&self) -> Item {
            let text = |thinking, phase| ItemContent::Text {
                text: "Words".into(),
                thinking,
                phase,
            };
            let tool = |name: &str| ItemContent::Tool {
                name: name.into(),
                input: String::new(),
                output: String::new(),
                status: ToolStatus::Succeeded,
            };
            let delivery =
                |kind, from: &str, sender: &str, summary: &str, body: &str| ItemContent::Delivery {
                    kind,
                    from: from.into(),
                    sender: sender.into(),
                    summary: summary.into(),
                    body: body.into(),
                };
            use DeliveryKind::{Message, Notice, Report};
            let (role, content) = match self.is.as_str() {
                "prompt" => (Role::User, text(false, Phase::Final)),
                "words" => (Role::Assistant, text(false, Phase::Final)),
                "narration" => (Role::Assistant, text(false, Phase::Commentary)),
                "thought" => (Role::Assistant, text(true, Phase::Final)),
                "command" => (
                    Role::Assistant,
                    ItemContent::Command {
                        label: String::new(),
                        command: "cargo test".into(),
                        working_directory: "/project".into(),
                        action: CommandAction::Run,
                        status: ToolStatus::Succeeded,
                        exit_code: Some(0),
                        duration_ms: None,
                        output: String::new(),
                    },
                ),
                "question" => (Role::Assistant, tool("AskUserQuestion")),
                "report" => (
                    Role::User,
                    delivery(Report, "", "survey", "Agent \"Survey\" finished", "Done"),
                ),
                "carried-on" => (
                    Role::User,
                    delivery(Notice, "", "", chat::CONTINUED_PAST_LIMIT_NOTICE, ""),
                ),
                "system-message" => (Role::System, delivery(Message, "tester", "", "", "Done")),
                "system-report" => (
                    Role::System,
                    delivery(Report, "", "survey", "Agent \"survey\" finished", "Done"),
                ),
                "system-agent-ended" => (
                    Role::System,
                    delivery(Notice, "", "survey", "Agent \"survey\" was stopped", ""),
                ),
                "system-command-ended" => (
                    Role::System,
                    delivery(Notice, "", "", "cargo test · failed (exit 1)", "Output"),
                ),
                "compacted" => (
                    Role::System,
                    delivery(Notice, "", "", "Context compacted", ""),
                ),
                "stopped" => (
                    Role::System,
                    delivery(Notice, "", "", chat::STOPPED_NOTICE, ""),
                ),
                "stopped-by-agent" => (
                    Role::System,
                    delivery(Notice, "Lead", "", "Lead stopped this turn", ""),
                ),
                "cut-short" => (
                    Role::System,
                    delivery(Notice, "", "", chat::CUT_SHORT_NOTICE, ""),
                ),
                "failed" => (
                    Role::System,
                    delivery(
                        Notice,
                        "provider-error:claude",
                        "",
                        "Claude couldn't answer",
                        "You've hit your limit",
                    ),
                ),
                other => panic!("no item is {other:?}"),
            };
            Item {
                id: self.is.clone(),
                role,
                content,
                started_at: self.start,
                at: self.at,
            }
        }
    }

    #[test]
    fn waits_are_no_work_here_or_on_the_phone() {
        let cases: Vec<Case> = serde_json::from_str(include_str!(
            "../../../../mobile-api/fixtures/worked-time.json"
        ))
        .unwrap();
        assert!(!cases.is_empty());
        for case in cases {
            let mut items: Vec<Item> = case.items.iter().map(Said::item).collect();
            let answer = case.answered.then(|| items.pop()).flatten();
            assert_eq!(
                time_worked(&items, answer.as_ref()),
                case.worked,
                "{}",
                case.name
            );
        }
    }
}
