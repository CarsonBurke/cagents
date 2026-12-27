//! What goes on for an agent that does nothing itself: the commands and
//! other tasks it left running, the subagents that wait for work of their
//! own, and the next turn it is scheduled to start.
//!
//! The daemon decides it with the agent's [`ActivityState`], and every view
//! says it in the words given here, so no two of them tell a person
//! different things about one agent.

use serde::{Deserialize, Serialize};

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
}

impl Tasks {
    pub fn new(tasks: impl IntoIterator<Item = Task>) -> Self {
        let mut tasks = tasks.into_iter();
        Self {
            listed: tasks.by_ref().take(MAX_LISTED).collect(),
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

/// What an agent whose state is [`ActivityState::Background`],
/// [`ActivityState::LeftRunning`] or [`ActivityState::Scheduled`] left going.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Background {
    pub tasks: Tasks,
    /// How many of its subagents wait for tasks of their own.
    pub subagents: u32,
    /// When the next turn it is scheduled to start is due, in Unix
    /// milliseconds, where that is known.
    pub wakes_at: Option<u64>,
}

impl Background {
    /// What goes on for an agent in `state`, without naming which tasks:
    /// "Waiting for a background command", or for one that finished, "A
    /// background command is still running".
    pub fn headline(&self, state: ActivityState, now: u64) -> String {
        let waits = state == ActivityState::Background;
        let count = self.tasks.len();
        if count > 0 {
            let noun = self.noun();
            return match (waits, count) {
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
            _ if waits => "Waiting for background work".into(),
            Some(at) if !overdue(at, now) => format!("Runs again at {}", when(at, now)),
            _ => "Runs again by itself".into(),
        }
    }

    /// What an agent that finished left going, in a few words for beside what
    /// else a line says of it: "Still running: cargo build".
    pub fn brief(&self, state: ActivityState, now: u64) -> String {
        match (self.tasks.listed.as_slice(), self.tasks.len()) {
            (_, 0) => self.headline(state, now),
            ([task], 1) if !task.label.is_empty() => format!("Still running: {}", task.label),
            _ => self.heading(ActivityState::LeftRunning),
        }
    }

    /// How many tasks go on for an agent in `state`, to stand over them where
    /// each has a line of its own: "Waiting for 2 commands", or for one that
    /// finished, "2 commands still running".
    pub fn heading(&self, state: ActivityState) -> String {
        let (noun, count) = (self.noun(), self.tasks.len());
        let plural = if count == 1 { "" } else { "s" };
        match (state == ActivityState::Background, count) {
            (true, 1) => format!("Waiting for a {noun}"),
            (true, count) => format!("Waiting for {count} {noun}s"),
            (false, count) => format!("{count} {noun}{plural} still running"),
        }
    }

    /// What stands before the name of the only task that goes on for an agent
    /// in `state`: "Waiting for a command:" or "Still running:".
    pub fn before_name(&self, state: ActivityState) -> String {
        if state == ActivityState::Background {
            format!("Waiting for a {}:", self.noun())
        } else {
            "Still running:".into()
        }
    }

    fn noun(&self) -> &'static str {
        if self.tasks.listed.iter().all(|task| task.command) {
            "command"
        } else {
            "task"
        }
    }

    /// What goes on, in a line that names it: "Waiting for a background
    /// command: cargo build".
    pub fn sentence(&self, state: ActivityState, now: u64) -> String {
        let headline = self.headline(state, now);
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

    /// Only an agent whose turn is open waits: nothing says a finished one
    /// waits for a server it was asked to bring up.
    #[test]
    fn a_running_command_is_named_and_waited_for_only_by_an_open_turn() {
        let server = running(Tasks::new([command("npm run dev")]));
        assert_eq!(
            server.headline(ActivityState::Background, 0),
            "Waiting for a background command"
        );
        assert_eq!(
            server.sentence(ActivityState::Background, 0),
            "Waiting for a background command: npm run dev"
        );
        assert_eq!(
            server.sentence(ActivityState::LeftRunning, 0),
            "A background command is still running: npm run dev"
        );
    }

    #[test]
    fn many_commands_are_counted_past_the_first_two() {
        let tasks = Tasks::new((0..12).map(|n| command(&format!("step {n}"))));
        assert_eq!((tasks.listed.len(), tasks.more), (MAX_LISTED, 4));
        assert_eq!(
            running(tasks).sentence(ActivityState::LeftRunning, 0),
            "12 background commands are still running: step 0, step 1 and 10 more"
        );
        let mixed = Tasks::new([command("make"), Task::new(None, "watch the log", false)]);
        assert_eq!(
            running(mixed).sentence(ActivityState::Background, 0),
            "Waiting for 2 background tasks: make, watch the log"
        );
    }

    #[test]
    fn a_task_nobody_named_is_not_shown_blank() {
        assert_eq!(
            running(Tasks::new([command(" \n")])).sentence(ActivityState::LeftRunning, 0),
            "A background command is still running"
        );
    }

    #[test]
    fn a_few_words_name_one_command_and_count_more() {
        let brief = |tasks| running(Tasks::new(tasks)).brief(ActivityState::LeftRunning, 0);
        assert_eq!(
            brief(vec![command("npm run dev")]),
            "Still running: npm run dev"
        );
        assert_eq!(brief(vec![command("")]), "1 command still running");
        let watch = Task::new(None, "watch the log", false);
        assert_eq!(brief(vec![command("make"), watch]), "2 tasks still running");
        assert_eq!(
            Background::default().brief(ActivityState::Scheduled, 0),
            "Runs again by itself"
        );
    }

    #[test]
    fn a_heading_counts_what_is_listed_beneath_it() {
        let heading = |state, tasks: &[Task]| {
            let background = running(Tasks::new(tasks.iter().cloned()));
            (background.heading(state), background.before_name(state))
        };
        let (make, watch) = (command("make"), Task::new(None, "watch the log", false));
        let said = |heading: &str, before: &str| (heading.to_owned(), before.to_owned());
        assert_eq!(
            heading(ActivityState::Background, std::slice::from_ref(&make)),
            said("Waiting for a command", "Waiting for a command:")
        );
        assert_eq!(
            heading(ActivityState::LeftRunning, std::slice::from_ref(&watch)),
            said("1 task still running", "Still running:")
        );
        assert_eq!(
            heading(ActivityState::Background, &[make.clone(), make.clone()]).0,
            "Waiting for 2 commands"
        );
        assert_eq!(
            heading(ActivityState::LeftRunning, &[make, watch]).0,
            "2 tasks still running"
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
            background.sentence(ActivityState::Background, 0),
            "Waiting for a subagent's background work"
        );
        background.subagents = 0;
        // Its turn is open for something the provider does not name.
        assert_eq!(
            background.sentence(ActivityState::Background, 0),
            "Waiting for background work"
        );
        let scheduled =
            |background: &Background, now| background.sentence(ActivityState::Scheduled, now);
        assert!(scheduled(&background, 0).starts_with("Runs again at "));
        assert_eq!(scheduled(&background, 10 * 60_000), "Runs again by itself");
        background.wakes_at = None;
        assert_eq!(scheduled(&background, 0), "Runs again by itself");
    }
}
