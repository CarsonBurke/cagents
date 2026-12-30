//! A message meant for the running turn is read only once the calls the turn
//! waits on have finished. While that is one long shell command, cagents asks
//! Claude Code to move that command to the background, as `backgroundTasks()`
//! in its SDK does: Claude reads the message at once, and the command runs on
//! and reports when it ends.
use super::*;

/// The first Claude Code release `background_tasks` was tried with. Its
/// `system/init` has no capability for it.
const MOVES_COMMANDS_SINCE: semver::Version = semver::Version::new(2, 1, 354);

pub(super) fn moves_commands(version: &str) -> bool {
    semver::Version::parse(version).is_ok_and(|version| version >= MOVES_COMMANDS_SINCE)
}

/// How long a command has run and a message has waited before the command
/// makes way.
struct Patience {
    command: Duration,
    message: Duration,
}

/// Of the foreground commands in two weeks of local transcripts, 84% ended
/// within 10 seconds; half of the others went on for over 20 more. Claude Code
/// reports a command some 3 seconds after it starts, which is where the count
/// begins.
const PERSON: Patience = Patience {
    command: Duration::from_secs(7),
    message: Duration::from_secs(5),
};

/// Fewer than 2% of commands run for 2 minutes, so agents that write to each
/// other leave each other's builds and tests alone.
const AGENT: Patience = Patience {
    command: Duration::from_secs(120),
    message: Duration::from_secs(60),
};

/// A command running in the foreground of the call that started it.
pub(super) struct ForegroundCommand {
    pub(super) task: String,
    call: Option<String>,
    since: Instant,
    /// Claude Code was asked to move it, which is done once whatever it says.
    asked: bool,
}

impl ForegroundCommand {
    pub(super) fn new(task: &str, call: Option<&str>) -> Self {
        Self {
            task: task.into(),
            call: call.map(str::to_owned),
            since: Instant::now(),
            asked: false,
        }
    }
}

impl Claude {
    pub(super) fn in_foreground(&self, task: &str) -> bool {
        self.foreground_tasks.iter().any(|known| known.task == task)
    }

    pub(super) fn left_foreground(&mut self, task: &str) {
        self.foreground_tasks.retain(|known| known.task != task);
    }

    /// The command the turn waits on, if it waits on nothing else and it can
    /// be moved. Claude Code runs the commands of one step in order, so moving
    /// one with others behind it would start the next, which may need its
    /// result, and the message would wait on.
    fn awaited_command(&self) -> Option<usize> {
        if !self.moves_commands
            || !self.ready
            || !self.activity.is_busy()
            || self.activity.is_compacting()
            || self.compaction.pending()
            || self.interruption.is_some()
            || self.send_now_may_act()
            || self.hand_over.is_some()
            || !self.pending.is_empty()
            || self.streams.is_open("")
        {
            return None;
        }
        let mut open = self.tools.iter().filter(|(key, tool)| {
            key.parent.is_none()
                && tool.status == Some(ToolStatus::Running)
                && !self.launches.contains(key)
                && !self.background_agents.contains(&key.id)
                && !key.id.starts_with("claude-task:")
        });
        let (call, tool) = open.next()?;
        if open.next().is_some() || !matches!(tool.kind, ToolKind::Command(_)) {
            return None;
        }
        self.foreground_tasks
            .iter()
            .position(|known| !known.asked && known.call.as_ref() == Some(&call.id))
    }

    /// The command to move for a waiting message, and when.
    fn command_move(&self) -> Option<(usize, Instant)> {
        if self.foreground_tasks.is_empty() || self.submissions.is_empty() {
            return None;
        }
        let command = self.awaited_command()?;
        let since = self.foreground_tasks[command].since;
        self.submissions
            .iter()
            .filter(|(id, message)| {
                message.mode == PromptMode::Steer
                    && message.deferred.is_some()
                    && message.hold.is_none()
                    && !message.missing
                    && !message.released
                    // Claude Code keeps a command for the turn's end.
                    && !message.input.preview.text.trim_start().starts_with('/')
                    && !self.taking_back(id)
            })
            .filter_map(|(_, message)| {
                let patience = if message.courier { AGENT } else { PERSON };
                let waiting = message.admitted_at?;
                Some((since + patience.command).max(waiting + patience.message))
            })
            .min()
            .map(|due| (command, due))
    }

    pub(super) fn command_move_deadline(&self) -> Option<Instant> {
        self.command_move().map(|(_, due)| due)
    }

    /// Asks Claude Code to move the command once a message has waited long
    /// enough. Its answer needs no handling: the command's own frames say that
    /// it moved, and if it did not, the message waits as it would have.
    pub(super) fn move_awaited_command(&mut self, now: Instant) -> Option<Step> {
        let (command, _) = self.command_move().filter(|(_, due)| *due <= now)?;
        let command = &mut self.foreground_tasks[command];
        command.asked = true;
        let call = command.call.clone()?;
        self.control(json!({
            "subtype":"background_tasks", "tool_use_id":call, "_cagents_automatic":true,
        }))
        .ok()
    }
}
