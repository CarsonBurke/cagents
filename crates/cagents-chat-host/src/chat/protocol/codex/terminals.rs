//! The commands Codex leaves running past the turn that started them.
//!
//! Codex keeps a background terminal alive after its turn, stopped or not,
//! and says nothing of it as the turn ends. It answers for the ones still
//! running when asked, and reports each one's end as the item it started as.
//! Codex does not wake when one ends: its next turn learns of it.

use super::*;
use crate::agent::background::{Task, Tasks};
use std::{collections::BTreeSet, time::Duration};

/// How long a request to stop a command is taken to be under way. The window
/// offers Stop again after 30 seconds, and that press has to ask anew.
const UNDER_WAY: Duration = Duration::from_secs(20);

#[derive(Default)]
pub(super) struct Terminals {
    /// This server ran before the conversation joined it, so it can hold
    /// terminals no turn seen here started.
    pub(super) joined_server: bool,
    /// A turn or a command ended while the list was being read, so the
    /// reading may be from before that.
    stale: bool,
    /// Commands in `active_items` whose turn ended before they did.
    left: BTreeSet<String>,
    /// What Codex last said runs, by the item it started as.
    running: Vec<(String, Task)>,
    published: Tasks,
    /// What [`Event::BackgroundCommands`] last said.
    published_commands: Vec<String>,
    /// The rows of commands stopped from here, which Codex reports as failed.
    stopped: BTreeSet<String>,
    /// This server lists its terminals but cannot end one.
    no_end: bool,
}

impl Terminals {
    pub(super) fn new(joined_server: bool) -> Self {
        Self {
            joined_server,
            ..Self::default()
        }
    }

    /// The row of a command its ended turn left running, if `item` is one.
    pub(super) fn holds(&self, item: &str) -> bool {
        self.left.contains(item)
    }

    pub(super) fn can_end(&self) -> bool {
        !self.no_end
    }

    /// Whether Codex last said that the command of `row` still runs.
    fn runs(&self, row: &str) -> bool {
        self.running
            .iter()
            .any(|(_, task)| task.item.as_deref() == Some(row))
    }
}

/// The exit code Codex gives a command that a signal ended, its own Stop
/// included.
const KILLED: i32 = -1;

/// Whether `error` says that this server doesn't know the request. Codex
/// answers a method it doesn't have as an invalid request, as it does much
/// else, so there only the words tell.
fn unknown_request(error: &Value) -> bool {
    match error["code"].as_i64() {
        Some(-32601) => true,
        Some(-32600) => error["message"].as_str().is_some_and(|message| {
            message.contains("unknown variant `thread/backgroundTerminals/")
        }),
        _ => false,
    }
}

/// The item ID Codex gave what `item_key` named.
fn provider_item(key: &str) -> &str {
    key.split_once('/').map_or(key, |(_, item)| item)
}

impl Codex {
    /// Settles what the ended turn had under way. Its commands may go on
    /// without it, so they are held until Codex says which do; `stopped`
    /// shows them stopped meanwhile, as most of a stopped turn's are.
    pub(super) fn end_turn_items(&mut self, stopped: bool, step: &mut Step) {
        if self.is_child || self.pending.len() >= MAX_PENDING {
            self.stop_active_items(step);
            return;
        }
        self.compaction_item = None;
        for (id, mut item) in std::mem::take(&mut self.active_items) {
            let command = matches!(item.content, ItemContent::Command { .. });
            if (!command || (stopped && !self.terminals.holds(&id)))
                && let Some(status @ ToolStatus::Running) = item.content.status_mut()
            {
                *status = ToolStatus::Stopped;
                step.events.push(Event::Item(item.clone()));
            }
            if command {
                self.terminals.left.insert(id.clone());
                self.active_items.insert(id, item);
            }
        }
        self.output_streams
            .retain(|id, _| self.active_items.contains_key(id));
        self.output_windows
            .retain(|id, _| self.active_items.contains_key(id));
        if (!self.terminals.left.is_empty() || !self.terminals.running.is_empty())
            && self.list_terminals(step).is_err()
        {
            self.stop_active_items(step);
        }
    }

    fn lists_terminals(&self) -> bool {
        self.pending
            .values()
            .any(|pending| matches!(pending, Pending::Terminals))
    }

    pub(super) fn list_terminals(&mut self, step: &mut Step) -> Result<(), String> {
        if self.lists_terminals() {
            self.terminals.stale = true;
            return Ok(());
        }
        self.call(
            step,
            "thread/backgroundTerminals/list",
            json!({"threadId":self.thread,"limit":100}),
            Pending::Terminals,
        )
    }

    /// What Codex says still runs, or `None` where it cannot say, which
    /// leaves the commands of ended turns stopped with them.
    pub(super) fn terminals_listed(
        &mut self,
        listed: Option<&Value>,
        step: &mut Step,
    ) -> Result<(), String> {
        if std::mem::take(&mut self.terminals.stale) && listed.is_some() {
            return self.list_terminals(step);
        }
        let listed = listed
            .and_then(|result| result["data"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|terminal| {
                Some((
                    terminal["itemId"].as_str()?,
                    terminal["command"].as_str().unwrap_or_default(),
                ))
            })
            .collect::<Vec<_>>();
        for id in std::mem::take(&mut self.terminals.left) {
            let runs = listed.iter().any(|(item, _)| *item == provider_item(&id));
            let status = if runs {
                ToolStatus::Running
            } else {
                ToolStatus::Stopped
            };
            let Some(item) = self.active_items.get_mut(&id) else {
                continue;
            };
            if let Some(shown) = item.content.status_mut()
                && *shown != status
            {
                *shown = status;
                step.events.push(Event::Item(item.clone()));
            }
            if runs {
                self.terminals.left.insert(id);
            } else {
                self.active_items.remove(&id);
                self.output_streams.remove(&id);
                self.output_windows.remove(&id);
            }
        }
        self.terminals.running = listed
            .into_iter()
            .filter_map(|(item, command)| {
                let row = self
                    .active_items
                    .keys()
                    .find(|id| provider_item(id) == item)
                    .cloned();
                // The running turn's own command is its work.
                if row.as_ref().is_some_and(|row| !self.terminals.holds(row)) {
                    return None;
                }
                Some((item.to_owned(), Task::new(row, command, true)))
            })
            .collect();
        self.publish_terminals(step);
        Ok(())
    }

    /// Stops the command of `row`. The process Codex calls it by is asked for
    /// first, since what an earlier list called it may since be another's.
    pub(super) fn stop_background(&mut self, row: String, step: &mut Step) -> Result<(), String> {
        if !self.terminals.can_end() {
            return Err(chat::STOPS_ELSEWHERE.into());
        }
        if !self.terminals.runs(&row) {
            return Err(chat::NOT_RUNNING.into());
        }
        let under_way = self.pending.values().any(|pending| match pending {
            Pending::FindTerminal { row: of, asked } | Pending::EndTerminal { row: of, asked } => {
                *of == row && asked.elapsed() < UNDER_WAY
            }
            _ => false,
        });
        if under_way {
            return Ok(());
        }
        self.call(
            step,
            "thread/backgroundTerminals/list",
            json!({"threadId":self.thread,"limit":100}),
            Pending::FindTerminal {
                row,
                asked: Instant::now(),
            },
        )
    }

    /// Ends the one terminal `listed` holds for the item of `row`, and none
    /// if it holds no such terminal or several.
    pub(super) fn end_terminal(
        &mut self,
        row: String,
        asked: Instant,
        listed: &Value,
        step: &mut Step,
    ) -> Result<(), String> {
        // It ended while the list was read, which can still hold it.
        if !self.terminals.runs(&row) {
            return self.list_terminals(step);
        }
        let mut terminals = listed["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|terminal| terminal["itemId"].as_str() == Some(provider_item(&row)));
        let process = match (terminals.next(), terminals.next()) {
            (Some(terminal), None) => terminal["processId"].as_str(),
            (None, _) => return self.terminal_unstopped(row, chat::NOT_RUNNING, step),
            _ => None,
        };
        let Some(process) = process else {
            return self.terminal_unstopped(row, "Codex didn't say which command it is", step);
        };
        self.call(
            step,
            "thread/backgroundTerminals/terminate",
            json!({"threadId":self.thread,"processId":process}),
            Pending::EndTerminal { row, asked },
        )
    }

    /// Codex answered a request to stop the command of `row`. Only the list
    /// says that it is gone.
    pub(super) fn terminal_stop_answered(
        &mut self,
        row: String,
        result: &Value,
        step: &mut Step,
    ) -> Result<(), String> {
        if result["terminated"] == true {
            self.terminals.stopped.insert(row);
            return self.list_terminals(step);
        }
        self.terminal_unstopped(row, "Codex left it running", step)
    }

    pub(super) fn terminal_stop_refused(
        &mut self,
        row: String,
        error: &Value,
        step: &mut Step,
    ) -> Result<(), String> {
        if unknown_request(error) {
            self.terminals.no_end = true;
            step.events.push(Event::Capabilities(self.capabilities()));
            return self.terminal_unstopped(row, "This version of Codex can't stop one", step);
        }
        let reason = error["message"].as_str().unwrap_or("Codex gave no reason");
        self.terminal_unstopped(row, reason, step)
    }

    /// Tells whoever asked that the command of `row` wasn't stopped, unless
    /// it has ended by itself, and has Codex say what does run.
    fn terminal_unstopped(
        &mut self,
        row: String,
        reason: &str,
        step: &mut Step,
    ) -> Result<(), String> {
        if self.terminals.runs(&row) {
            step.events.push(Event::Unstopped {
                item: row,
                reason: reason.into(),
            });
        }
        self.list_terminals(step)
    }

    /// Shows a command stopped from here as stopped, where Codex says that it
    /// failed. One that ended by itself before the stop reached it has an exit
    /// code of its own, whatever Codex answered.
    pub(super) fn show_stopped(&self, item: &mut Item) {
        let ItemContent::Command {
            status, exit_code, ..
        } = &mut item.content
        else {
            return;
        };
        if *status != ToolStatus::Failed || *exit_code != Some(KILLED) {
            return;
        }
        // The command's end can arrive before the answer to its stop.
        let ending = || {
            self.pending.values().any(
                |pending| matches!(pending, Pending::EndTerminal { row, .. } if *row == item.id),
            )
        };
        if self.terminals.stopped.contains(&item.id) || ending() {
            *status = ToolStatus::Stopped;
            *exit_code = None;
        }
    }

    /// A command ended. `item` is Codex's own name for it.
    pub(super) fn terminal_ended(&mut self, item: &str, step: &mut Step) {
        self.terminals.left.retain(|id| provider_item(id) != item);
        self.terminals.running.retain(|(id, _)| id != item);
        self.terminals.stale |= self.lists_terminals();
        self.publish_terminals(step);
    }

    /// The thread is gone from its server, and its terminals with it.
    pub(super) fn terminals_lost(&mut self, step: &mut Step) {
        for id in std::mem::take(&mut self.terminals.left) {
            self.output_streams.remove(&id);
            self.output_windows.remove(&id);
            if let Some(mut item) = self.active_items.remove(&id)
                && let Some(status @ ToolStatus::Running) = item.content.status_mut()
            {
                *status = ToolStatus::Stopped;
                step.events.push(Event::Item(item));
            }
        }
        self.terminals.running.clear();
        self.publish_terminals(step);
    }

    fn publish_terminals(&mut self, step: &mut Step) {
        let running = &self.terminals.running;
        let tasks = Tasks::new(running.iter().map(|(_, task)| task.clone()));
        let commands = running
            .iter()
            .map(|(_, task)| task.label.clone())
            .collect::<Vec<_>>();
        if tasks != self.terminals.published {
            self.terminals.published = tasks.clone();
            step.events.push(Event::BackgroundTasks(tasks.len()));
            step.events.push(Event::LeftRunning(tasks));
        }
        if commands != self.terminals.published_commands {
            self.terminals.published_commands.clone_from(&commands);
            step.events.push(Event::BackgroundCommands(commands));
        }
    }
}
