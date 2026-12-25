//! The commands Codex leaves running past the turn that started them.
//!
//! Codex keeps a background terminal alive after its turn, stopped or not,
//! and says nothing of it as the turn ends. It answers for the ones still
//! running when asked, and reports each one's end as the item it started as.
//! Codex does not wake when one ends: its next turn learns of it.

use super::*;
use crate::agent::background::{Task, Tasks};
use std::collections::BTreeSet;

/// A command that runs past its turn.
struct Terminal {
    /// The item it started as.
    item: String,
    /// What Codex ends it by.
    process: Option<String>,
    task: Task,
}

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
    /// What Codex last said runs.
    running: Vec<Terminal>,
    published: Tasks,
    /// What [`Event::BackgroundCommands`] last said.
    published_commands: Vec<String>,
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
                    terminal["processId"].as_str(),
                ))
            })
            .collect::<Vec<_>>();
        for id in std::mem::take(&mut self.terminals.left) {
            let runs = listed.iter().any(|(item, ..)| *item == provider_item(&id));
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
            .filter_map(|(item, command, process)| {
                let row = self
                    .active_items
                    .keys()
                    .find(|id| provider_item(id) == item)
                    .cloned();
                // The running turn's own command is its work.
                if row.as_ref().is_some_and(|row| !self.terminals.holds(row)) {
                    return None;
                }
                Some(Terminal {
                    item: item.to_owned(),
                    process: process.map(str::to_owned),
                    task: Task::new(row, command, true),
                })
            })
            .collect();
        self.publish_terminals(step);
        Ok(())
    }

    /// Ends the one command [`Tasks`] lists as `item`.
    pub(super) fn stop_terminal(&mut self, item: &str) -> Result<Step, String> {
        let terminal = self
            .terminals
            .running
            .iter()
            .find(|terminal| terminal.task.item.as_deref() == Some(item))
            .ok_or(chat::TASK_NOT_RUNNING)?;
        let process = terminal
            .process
            .clone()
            .ok_or("Codex didn't say how to stop this command")?;
        let mut step = Step::default();
        self.call(
            &mut step,
            "thread/backgroundTerminals/terminate",
            json!({"threadId":self.thread,"processId":process}),
            Pending::StopTerminal,
        )?;
        step.prompt_acknowledgement = step
            .writes
            .last()
            .and_then(|frame| frame["id"].as_str())
            .map(|request| PromptAcknowledgement::Pending(request.into()));
        Ok(step)
    }

    /// How the request to end one command went, for whoever asked, and what
    /// still runs, which Codex is asked again.
    pub(super) fn terminal_stopped(
        &mut self,
        request: String,
        result: Result<(), String>,
        step: &mut Step,
    ) -> Result<(), String> {
        step.prompt_acknowledgement = Some(PromptAcknowledgement::Settled { request, result });
        self.list_terminals(step)
    }

    /// A command ended. `item` is Codex's own name for it.
    pub(super) fn terminal_ended(&mut self, item: &str, step: &mut Step) {
        self.terminals.left.retain(|id| provider_item(id) != item);
        self.terminals
            .running
            .retain(|terminal| terminal.item != item);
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
        let tasks = Tasks::new(running.iter().map(|terminal| terminal.task.clone()));
        let commands = running
            .iter()
            .map(|terminal| terminal.task.label.clone())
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
