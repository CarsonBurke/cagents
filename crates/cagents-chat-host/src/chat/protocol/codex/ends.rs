//! What ended after Codex left it running, and its model has not heard of.
//!
//! Codex starts no turn when a background command or a subagent ends. A
//! subagent's report waits for the next turn. A command's end is told by
//! nothing: the model learns of it only by polling, and Codex reports no such
//! poll, so each turn's own record says what its model was told. Where that
//! leaves a doubt, the end counts as known.

use super::*;
use crate::agent::background::{End, Task};

/// The ends of each kind kept; the oldest go first.
const MAX_ENDS: usize = 32;
/// How many turns may end without reading of a command's end before it is no
/// longer listed: one the person began, and one that told of it.
const MAX_TURNS: u8 = 2;
/// Codex waits at least this long for a command before it leaves it running,
/// so the call that ran a shorter one returned its end.
const SHORTEST_LEFT_MS: u64 = 250;

/// A command's end, and what the model knows the command by.
struct CommandEnd {
    end: End,
    session: u64,
    /// A turn before the one it ended in had left it running.
    left: bool,
    /// The turns that ended without reading of it.
    turns: u8,
}

#[derive(Default)]
pub(super) struct Ends {
    commands: Vec<CommandEnd>,
    /// Commands that ended in the running turn, whose model may yet read it.
    in_turn: Vec<CommandEnd>,
    subagents: Vec<End>,
    /// The turn gave its final answer: what a subagent reports from here on
    /// waits for the next.
    answered: bool,
    /// The last turn did not complete, which may have cut commands off.
    cut_short: bool,
    published: Vec<End>,
}

fn keep<T>(ends: &mut Vec<T>, end: T) {
    if ends.len() >= MAX_ENDS {
        ends.remove(0);
    }
    ends.push(end);
}

/// Whether a signal ended the command, as a kill or an interrupt does.
fn signalled(item: &Value) -> bool {
    item["exitCode"]
        .as_i64()
        .is_some_and(|code| code < 0 || [129, 130, 137, 143].contains(&code))
}

impl Codex {
    /// A command ended. `turn` started it. Comes before its row and its place
    /// among the running commands go.
    pub(super) fn command_ended(&mut self, turn: &str, item: &Value) {
        let (Some(id), Some(session)) = (
            item["id"].as_str(),
            item["processId"].as_str().and_then(|id| id.parse().ok()),
        ) else {
            return;
        };
        if self.is_child || item["status"] == "declined" {
            return;
        }
        let key = item_key(turn, id);
        let listed = self.terminals.lists(id);
        let left = listed || self.terminals.holds(&key);
        let ended = CommandEnd {
            end: End {
                id: key,
                subagent: false,
                label: Task::new(None, item["command"].as_str().unwrap_or_default(), true).label,
                failed: item["status"] != "completed",
                at: chat::now_ms().unwrap_or_default(),
            },
            session,
            left,
            turns: 0,
        };
        if self.activity.turn_is_busy() {
            let short = item["durationMs"]
                .as_u64()
                .is_some_and(|ms| ms < SHORTEST_LEFT_MS);
            // A signal during a turn is most likely the agent's own.
            if (left || !short) && !signalled(item) {
                keep(&mut self.ends.in_turn, ended);
            }
        } else if listed || (left && !self.ends.cut_short) {
            keep(&mut self.ends.commands, ended);
        }
    }

    /// Any thread's turn completed. One of a subagent this conversation
    /// started is an end, unless the model hears of it in its own turn.
    pub(super) fn subagent_ended(&mut self, id: &str, turn: &Value, step: &mut Step) {
        let failed = match agent_status(&turn["status"]) {
            Some(ToolStatus::Succeeded) => false,
            Some(ToolStatus::Failed) => true,
            _ => return,
        };
        let Some(turn) = turn["id"].as_str() else {
            return;
        };
        let known = self.child_lineage.get(id);
        let parent = self
            .children
            .get(id)
            .and_then(|child| child.parent_child.as_deref())
            .or_else(|| known.and_then(|known| known.parent.as_deref()));
        if self.is_child
            || known.is_none_or(|known| known.deleted)
            || parent.is_some_and(|parent| Some(parent) != self.thread.as_deref())
            || (self.activity.turn_is_busy() && !self.ends.answered)
            || self.ends.subagents.iter().any(|end| end.id == turn)
        {
            return;
        }
        let label = self
            .child_names
            .get(id)
            .map(|(_, name)| name.clone())
            .unwrap_or_default();
        keep(
            &mut self.ends.subagents,
            End {
                id: turn.into(),
                subagent: true,
                label,
                failed,
                at: chat::now_ms().unwrap_or_default(),
            },
        );
        self.publish_ends(step);
    }

    /// The model takes the reports waiting for it, as a turn begins and as
    /// one goes on past its answer.
    pub(super) fn reports_taken(&mut self, step: &mut Step) {
        self.ends.answered = false;
        self.ends.subagents.clear();
        self.publish_ends(step);
    }

    /// An item of the running turn, which its final answer closes to reports
    /// and anything started after that opens again.
    pub(super) fn turn_went_on(&mut self, item: &Value, done: bool, step: &mut Step) {
        if done && item["type"] == "agentMessage" && item["phase"] == "final_answer" {
            self.ends.answered = true;
        } else if !done && self.ends.answered && item["type"] != "agentMessage" {
            self.reports_taken(step);
        }
    }

    /// The running turn ended: keeps the commands' ends its model was not
    /// told of. A turn cut short tells of none that came during it.
    pub(super) fn turn_read_ends(&mut self, turn: &str, status: &Value, step: &mut Step) {
        let in_turn = std::mem::take(&mut self.ends.in_turn);
        self.ends.cut_short = status != "completed";
        if self.is_child || status == "interrupted" {
            return;
        }
        let mut ends = std::mem::take(&mut self.ends.commands);
        ends.extend(in_turn);
        if ends.is_empty() {
            return;
        }
        let mut sessions = ends
            .iter()
            .map(|end| (end.session, end.left))
            .collect::<BTreeMap<_, _>>();
        let read = self.thread.as_deref().is_some_and(|thread| {
            rollout::turn_sessions(&self.expected_home, thread, turn, &mut sessions).is_some()
        });
        ends.retain_mut(|end| {
            end.turns += 1;
            // From now on a turn before the running one left it.
            end.left = true;
            read && end.turns <= MAX_TURNS && sessions.get(&end.session) == Some(&true)
        });
        ends.drain(..ends.len().saturating_sub(MAX_ENDS));
        self.ends.commands = ends;
        self.publish_ends(step);
    }

    /// The thread is gone from its server. No turn will tell what the
    /// running one read.
    pub(super) fn turn_ends_lost(&mut self) {
        self.ends.in_turn.clear();
    }

    pub(super) fn publish_ends(&mut self, step: &mut Step) {
        let ends = self
            .ends
            .commands
            .iter()
            .map(|command| &command.end)
            .chain(&self.ends.subagents)
            .cloned()
            .collect::<Vec<_>>();
        if ends != self.ends.published {
            self.ends.published.clone_from(&ends);
            step.events.push(Event::BackgroundEnds(ends));
        }
    }
}
