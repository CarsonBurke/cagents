//! What goes on for an agent that does nothing itself: the commands and
//! other tasks it left running, the subagents that wait for work of their
//! own, and the next turn it is scheduled to start.
//!
//! The daemon decides it with the agent's [`ActivityState`], and every view
//! says it in the words given here, so no two of them tell a person
//! different things about one agent.

use serde::{Deserialize, Serialize};

#[cfg(doc)]
use super::ActivityState;
use crate::{
    chat::schedule::{overdue, when},
    terminal_ipc::{BACKGROUND_WORK, decoding_before},
};

/// How many running tasks are named; the rest are only counted.
pub const MAX_LISTED: usize = 8;

/// How much of a task's name is kept.
pub const MAX_LABEL_BYTES: usize = 160;

/// How many tasks a sentence names before it counts the rest.
const NAMED: usize = 2;

/// One thing an agent left running.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    /// The transcript row of the call that started it, where the provider
    /// says which that was.
    pub item: Option<String>,
    /// What the agent called it, or else its command line, in one line.
    /// Empty when the provider named neither.
    pub label: String,
    /// Whether it is a shell command, rather than a monitor or another kind
    /// of task the provider runs.
    pub command: bool,
}

impl Task {
    pub fn new(item: Option<String>, label: &str, command: bool) -> Self {
        let mut line = label
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_default()
            .to_owned();
        if line.len() > MAX_LABEL_BYTES {
            line.truncate(line.floor_char_boundary(MAX_LABEL_BYTES));
            line.push('…');
        }
        Self {
            item,
            label: line,
            command,
        }
    }
}

/// The tasks a provider reports running, oldest first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tasks {
    /// The first [`MAX_LISTED`] of them.
    pub listed: Vec<Task>,
    /// How many more there are.
    pub more: u32,
    /// Whether the provider starts the agent again when one of them ends.
    /// Otherwise the agent learns of it only in its next turn, so nothing
    /// says that it waits for them.
    pub reports_back: bool,
}

impl Tasks {
    pub fn new(tasks: impl IntoIterator<Item = Task>, reports_back: bool) -> Self {
        let mut tasks = tasks.into_iter();
        let listed = tasks.by_ref().take(MAX_LISTED).collect::<Vec<_>>();
        Self {
            // Nothing runs, so nothing is said of how it would report.
            reports_back: reports_back && !listed.is_empty(),
            listed,
            more: u32::try_from(tasks.count()).unwrap_or(u32::MAX),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.listed.is_empty() && self.more == 0
    }

    pub fn len(&self) -> usize {
        self.listed.len() + self.more as usize
    }
}

/// What an agent whose state is [`ActivityState::Background`] or
/// [`ActivityState::Scheduled`] left going.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Background {
    pub tasks: Tasks,
    /// How many of its subagents wait for tasks of their own.
    pub subagents: u32,
    /// When the next turn it is scheduled to start is due, in Unix
    /// milliseconds, where that is known.
    pub wakes_at: Option<u64>,
    /// Whether what the user last asked for goes on: the agent's own turn is
    /// held open by its tasks, or a subagent's work is. Without it the agent
    /// finished, and only left something running.
    pub unfinished: bool,
}

impl Background {
    /// Whether the agent goes on by itself once what it left running ends,
    /// as one waiting for a build does and one that left a server up doesn't.
    pub fn is_awaited(&self) -> bool {
        self.unfinished || self.subagents > 0 || self.tasks.reports_back
    }

    /// What goes on, without naming which tasks: "Waiting for a background
    /// command".
    pub fn headline(&self, now: u64) -> String {
        let count = self.tasks.len();
        if count > 0 {
            let commands = self.tasks.listed.iter().all(|task| task.command);
            let noun = if commands { "command" } else { "task" };
            return match (self.tasks.reports_back || self.unfinished, count) {
                (true, 1) => format!("Waiting for a background {noun}"),
                (true, count) => format!("Waiting for {count} background {noun}s"),
                (false, 1) => format!("A background {noun} is still running"),
                (false, count) => format!("{count} background {noun}s are still running"),
            };
        }
        match self.subagents {
            0 => {}
            1 => return "Waiting for a subagent's background work".into(),
            count => return format!("Waiting for {count} subagents' background work"),
        }
        match self.wakes_at {
            _ if self.unfinished => "Waiting for background work".into(),
            Some(at) if !overdue(at, now) => format!("Runs again at {}", when(at, now)),
            _ => "Runs again by itself".into(),
        }
    }

    /// What goes on, in a line that names it: "Waiting for a background
    /// command: cargo build".
    pub fn sentence(&self, now: u64) -> String {
        let headline = self.headline(now);
        let named = self
            .tasks
            .listed
            .iter()
            .map(|task| task.label.as_str())
            .filter(|label| !label.is_empty())
            .take(NAMED)
            .collect::<Vec<_>>();
        if named.is_empty() {
            return headline;
        }
        let rest = self.tasks.len() - named.len();
        let more = if rest == 0 {
            String::new()
        } else {
            format!(" and {rest} more")
        };
        format!("{headline}: {}{more}", named.join(", "))
    }
}

/// Reads what goes on for an agent, which a source from before
/// [`BACKGROUND_WORK`] never sends.
pub(crate) fn since_background_work<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Background>, D::Error> {
    if decoding_before(BACKGROUND_WORK) {
        return Ok(None);
    }
    Option::deserialize(deserializer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(label: &str) -> Task {
        Task::new(None, label, true)
    }

    fn running(tasks: Tasks) -> Background {
        Background {
            tasks,
            ..Background::default()
        }
    }

    #[test]
    fn a_running_command_is_named() {
        let build = running(Tasks::new([command("cargo build")], true));
        assert_eq!(build.headline(0), "Waiting for a background command");
        assert_eq!(
            build.sentence(0),
            "Waiting for a background command: cargo build"
        );
    }

    /// Nothing says an agent waits for a command it will not be told of.
    #[test]
    fn a_command_that_does_not_report_back_is_only_still_running() {
        let mut server = running(Tasks::new([command("npm run dev")], false));
        assert_eq!(
            server.sentence(0),
            "A background command is still running: npm run dev"
        );
        // Its turn stays open for it, so it does wait.
        server.unfinished = true;
        assert_eq!(
            server.sentence(0),
            "Waiting for a background command: npm run dev"
        );
    }

    #[test]
    fn many_commands_are_counted_past_the_first_two() {
        let commands = (0..12).map(|n| command(&format!("step {n}")));
        let tasks = Tasks::new(commands, true);
        assert_eq!((tasks.listed.len(), tasks.more), (MAX_LISTED, 4));
        assert_eq!(
            running(tasks).sentence(0),
            "Waiting for 12 background commands: step 0, step 1 and 10 more"
        );
        let mixed = Tasks::new(
            [command("make"), Task::new(None, "watch the log", false)],
            true,
        );
        assert_eq!(
            running(mixed).sentence(0),
            "Waiting for 2 background tasks: make, watch the log"
        );
    }

    #[test]
    fn a_task_nobody_named_is_not_shown_blank() {
        let tasks = Tasks::new([command(" \n")], true);
        assert_eq!(
            running(tasks).sentence(0),
            "Waiting for a background command"
        );
    }

    #[test]
    fn a_label_is_one_bounded_line() {
        let task = Task::new(None, &format!("\n  {}\nsecond", "é".repeat(200)), true);
        assert!(task.label.len() <= MAX_LABEL_BYTES + '…'.len_utf8());
        assert!(task.label.ends_with('…') && !task.label.contains('\n'));
    }

    #[test]
    fn subagents_and_scheduled_turns_are_said_where_no_task_is_known() {
        let mut background = Background {
            subagents: 1,
            wakes_at: Some(60_000),
            ..Background::default()
        };
        assert_eq!(
            background.sentence(0),
            "Waiting for a subagent's background work"
        );
        background.subagents = 0;
        assert!(background.sentence(0).starts_with("Runs again at "));
        assert_eq!(background.sentence(10 * 60_000), "Runs again by itself");
        background.wakes_at = None;
        assert_eq!(background.sentence(0), "Runs again by itself");
        // Its turn is open for something the provider does not name.
        background.unfinished = true;
        assert_eq!(background.sentence(0), "Waiting for background work");
    }
}
