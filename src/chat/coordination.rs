//! What an agent did to work with other agents, or with the person, read off
//! the step it took.
//!
//! What arrives in a conversation from another agent already has a typed
//! item of its own, [`super::ItemContent::Delivery`]. What leaves it did not:
//! a message sent with `cagents send` was a shell command whose message was a
//! quoted argument, and a subagent started with Claude's `Agent` tool was a
//! tool call whose prompt was a JSON string. A reader asking "what did it tell
//! the other session?" had to read it out of an argv. A plan Claude proposed
//! for the person to approve was a tool call too, whose plan was a JSON
//! string and whose result was written for the model.
//!
//! Recognition happens here, at presentation, rather than in the adapters:
//! the command an agent typed is the same whichever provider ran it, and a
//! transcript recorded before this existed is read the same way as a live
//! one. The item itself is untouched, so the raw command and its output stay
//! one click away.

use super::{Item, ItemContent, ToolStatus, antigravity_tool, shell};
use crate::agent::Provider;
use serde_json::Value;

/// One coordinating step, and the subagents of this conversation it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coordination {
    pub kind: Kind,
    /// What the step's output says about how it went.
    pub outcome: Outcome,
    /// Subagents that the step started or addressed, by an ID a subagent of
    /// this conversation's snapshot answers to: the one it is listed under,
    /// or the one its provider addresses it by. A view offers only those it
    /// finds.
    pub subagents: Vec<String>,
    /// Whether the step is a `cagents` command, which addresses sessions,
    /// rather than a provider's own tool, which addresses its agents.
    pub cli: bool,
    /// Where the step is one of several `cagents` invocations one command
    /// ran, which of the command's output is its own and how far the
    /// command got. `None` for a step that is its item's only one.
    pub sequence: Option<Sequenced>,
}

/// One of several invocations a command ran, in that command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sequenced {
    /// The lines of the command's output the invocation printed, as a byte
    /// range of that output.
    pub output: std::ops::Range<usize>,
    pub progress: Progress,
    /// Its standard output went elsewhere, as to `/dev/null` or a file, so
    /// printing nothing confirms nothing about it.
    pub hidden: bool,
}

/// How far a command of several invocations got, from one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// A later invocation has printed, so this one ended.
    Passed,
    /// It printed last, or the command printed nothing yet and it runs
    /// first: how the command stands is how it does.
    Last,
    /// Neither it nor anything after it has printed: it is yet to run, or
    /// never ran.
    Ahead,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// Words for another agent: the part a reader wants to read.
    Message(Outbound),
    /// Agents started on a prompt.
    Spawn(Spawn),
    /// A plan proposed for the person to approve.
    Plan(Plan),
    /// A page shown in the conversation for the person to open.
    Artifact(Artifact),
    /// Anything else, which a step's one line describes.
    Act(Act),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outbound {
    pub kind: OutboundKind,
    /// Who it is for, as the agent named them: a session ID or a prefix of
    /// one, `parent`, an agent's name, or the ID of the message answered.
    /// Empty where the provider names no one.
    pub to: String,
    pub body: Text,
    /// The sender's own one-line account of it, where it wrote one.
    pub summary: String,
    /// Whether the command holds the turn until an answer arrives.
    pub waits: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboundKind {
    /// A message to another session.
    Send,
    /// A message whose sender waits for the answer.
    Ask,
    /// An answer to a message this session received.
    Reply,
    /// A follow-up prompt to an agent this one started.
    Prompt,
    /// A subagent's final report to the conversation that started it.
    Report,
}

/// A message or a prompt, as far as the step shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Text {
    Inline(String),
    /// Read from this file, whose contents the transcript never saw.
    File(String),
    /// Read from standard input the line does not show.
    Unseen,
}

impl Text {
    pub fn inline(&self) -> Option<&str> {
        match self {
            Self::Inline(text) => Some(text),
            Self::File(_) | Self::Unseen => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Spawn {
    pub agents: Vec<Delegate>,
    /// A brief every agent shares, given beside their own tasks.
    pub brief: String,
    pub provider: String,
    pub model: String,
    pub effort: String,
    pub directory: String,
    /// Explicit membership or the channel returned by the CLI. Unknown for
    /// provider-native agents and commands whose output did not expose it.
    pub channel: Option<crate::model::ChannelId>,
    pub placement: Option<crate::agent_execution::Placement>,
    /// Whether the step holds the turn until the agents finish.
    pub waits: bool,
}

/// A page an agent showed with `cagents artifact show`, as its command gave
/// it; what the daemon kept is in the step's [`Outcome::artifact`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    /// The file it named, as the command did.
    pub file: String,
    /// The title it gave, where it gave one.
    pub title: Option<String>,
}

impl Artifact {
    /// What the page is called before the daemon has said: the title the
    /// command gave, else the file's name.
    pub fn given_title(&self) -> String {
        self.title.clone().unwrap_or_else(|| {
            crate::artifact::clean_title(&std::path::Path::new(&self.file).file_name().map_or_else(
                || self.file.clone(),
                |name| name.to_string_lossy().into_owned(),
            ))
        })
    }
}

/// A plan an agent proposed, and how the person answered it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// The plan's Markdown, empty where the step doesn't carry it.
    pub text: String,
    /// The plan's first heading, which names it.
    pub title: String,
    /// How the person answered, where the step records that.
    pub answer: Option<PlanAnswer>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanAnswer {
    /// Approved, carried out as the label says, where it is known.
    Approved(Option<String>),
    /// Sent back with what should change, which may be nothing.
    KeptPlanning(String),
}

impl Plan {
    fn of(text: &str, output: &str) -> Self {
        use super::plan::Outcome;
        Self {
            text: text.to_owned(),
            title: Self::heading(text)
                .map(|(_, title)| title.to_owned())
                .unwrap_or_default(),
            answer: Outcome::read(output).map(|outcome| match outcome {
                Outcome::Approved(how) => PlanAnswer::Approved(how.map(str::to_owned)),
                Outcome::KeptPlanning(feedback) => PlanAnswer::KeptPlanning(feedback.to_owned()),
            }),
        }
    }

    /// The plan's first ATX heading with words in it, as the byte range of
    /// its line and its words.
    fn heading(text: &str) -> Option<(std::ops::Range<usize>, &str)> {
        let mut start = 0;
        for line in text.split_inclusive('\n') {
            let range = start..start + line.len();
            start = range.end;
            let Some(heading) = line.trim_start().strip_prefix('#') else {
                continue;
            };
            let heading = heading.trim_start_matches('#');
            if !heading.starts_with([' ', '\t']) {
                continue;
            }
            let title = heading.trim().trim_end_matches('#').trim();
            if !title.is_empty() {
                return Some((range, title));
            }
        }
        None
    }

    /// The plan without the heading that is its title.
    pub fn untitled(&self) -> String {
        match Self::heading(&self.text) {
            Some((range, _)) => [&self.text[..range.start], &self.text[range.end..]].concat(),
            None => self.text.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delegate {
    /// The handle it was given, such as `reviewer`.
    pub name: String,
    /// Its type, such as `Explore`, `scout`, or a provider's role name.
    pub kind: String,
    /// The one line the starter wrote about the task.
    pub description: String,
    pub prompt: Text,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    Sessions,
    Whoami,
    Inbox {
        waits: bool,
    },
    Agents,
    Status {
        agents: Vec<String>,
    },
    Wait {
        agents: Vec<String>,
    },
    /// What one agent asks, or what all of them do.
    Requests {
        agent: Option<String>,
    },
    Answer {
        agent: String,
        request: String,
        action: String,
    },
    Interrupt {
        agent: String,
    },
    Close {
        agents: Vec<String>,
    },
    Resume {
        agents: Vec<String>,
    },
    /// Background work stopped by its task ID.
    Stop {
        task: String,
    },
    /// Background work's output read by its task ID.
    Output {
        task: String,
    },
    Linear {
        verb: &'static str,
        /// What it acted on: a ticket, a query, or a phrase for the ticket
        /// linked to this checkout. Empty when the verb says it all.
        subject: String,
    },
    /// Any other `cagents` command, by its subcommand path.
    Cli(String),
}

/// What a `cagents` command reported about the step, read from its output.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    pub receipt: Option<Receipt>,
    /// What a provider's own message tool said became of the message.
    pub delivery: Option<Delivery>,
    /// Messages the command printed: the answers an `ask` waited for, or
    /// what an inbox held.
    pub messages: Vec<Received>,
    pub run: Option<Run>,
    /// The page the daemon kept, as the CLI reported it.
    pub artifact: Option<crate::artifact::Shown>,
    /// What the CLI said went wrong, which a pipeline such as `| tail -1`
    /// can print while the step itself reports success.
    pub error: Option<String>,
    /// Whether the step's output is only the provider's record of the agents
    /// it addressed, as Codex's map of thread IDs to their states is, rather
    /// than anything said to a reader.
    pub agent_states: bool,
    /// What that record says went wrong with an agent the step reached,
    /// which tells why the step failed where it did. Unlike [`Self::error`],
    /// it does not make a step that went through a failure: an agent can
    /// have failed before a message reached it.
    pub agent_error: Option<String>,
}

/// The CLI's confirmation that a message was accepted for delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    /// The message's short ID, which an answer to it refers to.
    pub message: String,
    /// The recipient as the CLI names it: `session 95fcd1b9 "Title"`.
    pub recipient: String,
    pub arrival: Arrival,
}

pub use crate::control::Arrival;

/// What became of a message a provider's own tool sent to one of its agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// Accepted for the agent to read at its next step.
    Queued,
    /// The agent had stopped, and the message started it again.
    Resumed,
    /// Left in another session's inbox for it to read.
    Inbox,
    /// Accepted, in words this reading does not know.
    Sent,
}

/// A message as the CLI prints one it received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Received {
    pub id: String,
    /// The sender as the CLI names it.
    pub from: String,
    pub body: String,
}

/// A started agent's run, as far as the command saw it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Run {
    /// The agent's short ID.
    pub agent: String,
    /// Resolved launch metadata, where the CLI's reply exposed it. Empty
    /// strings and an absent channel mean unknown, never inherited guesses.
    pub provider: String,
    pub model: String,
    pub effort: String,
    pub channel: Option<crate::model::ChannelId>,
    pub placement: Option<crate::agent_execution::Placement>,
    /// The channel it went to, where the CLI said that is not the starting
    /// conversation's own view.
    pub placed_in: Option<crate::control::PlacedIn>,
    /// Where the command waited on it, how the run stood when it stopped.
    pub state: Option<crate::agent_execution::State>,
    pub timed_out: bool,
    /// The end of what the agent answered, where the command waited for it.
    pub result: String,
}

/// A bounded candidate check for callers which schedule recognition off-thread.
/// Short ordinary commands can be excluded without parsing shell syntax. Long
/// commands are always candidates; arbitrary quoting/JSON is read by the worker.
pub fn may_recognize(item: &Item, provider: Provider) -> bool {
    match &item.content {
        ItemContent::Command { command, .. } => command.len() > 2048 || names_program(command),
        ItemContent::Tool { name, .. } => match provider {
            Provider::Claude => matches!(
                name.as_str(),
                "Agent"
                    | "Task"
                    | "SendMessage"
                    | "SubagentHandback"
                    | "TaskStop"
                    | "KillShell"
                    | "TaskOutput"
                    | "ExitPlanMode"
            ),
            Provider::Codex => matches!(
                name.as_str(),
                "spawnAgent"
                    | "spawn_agent"
                    | "sendInput"
                    | "send_input"
                    | "wait"
                    | "closeAgent"
                    | "close_agent"
                    | "resumeAgent"
                    | "resume_agent"
                    | "sendMessage"
                    | "followupTask"
                    | "interruptAgent"
                    | "listAgents"
            ),
            Provider::Omp => matches!(name.as_str(), "task" | "hub"),
            Provider::Antigravity => matches!(
                antigravity_tool(name),
                ANTIGRAVITY_SUBAGENT | ANTIGRAVITY_MESSAGE | ANTIGRAVITY_MANAGE
            ),
            Provider::Muse => matches!(
                name.as_str(),
                "subagent_spawn"
                    | "Agent"
                    | "subagent_send_message"
                    | "subagent_wait"
                    | "subagent_read_result"
                    | "subagent_status"
                    | "subagent_cancel"
                    | "send_session_message"
                    | "list_peer_sessions"
            ),
            // Its coordination tools aren't read yet.
            Provider::OpenCode | Provider::Vibe => false,
        },
        _ => false,
    }
}

/// What `item` did to coordinate, when it did anything of the kind.
///
/// `provider` is the conversation's, which is what gives a tool's name its
/// meaning: a tool called `task` is OMP's subagent launcher and nobody
/// else's.
///
/// A step is usually one coordination. A shell command that runs several
/// `cagents` invocations, such as two messages one after the other, is one
/// for each, in the order they ran.
pub fn recognize(item: &Item, provider: Provider) -> Vec<Coordination> {
    if !may_recognize(item, provider) {
        return Vec::new();
    }
    match &item.content {
        ItemContent::Command {
            command, output, ..
        } => cli(command, output),
        ItemContent::Tool {
            name,
            input,
            output,
            ..
        } => native(provider, &item.id, name, input, output)
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

impl Coordination {
    /// Whether the step is drawn as a card of its own, for the words it
    /// carries, rather than as one line among the others.
    pub fn is_card(&self) -> bool {
        matches!(
            self.kind,
            Kind::Message(_) | Kind::Spawn(_) | Kind::Plan(_) | Kind::Artifact(_)
        )
    }

    /// Whether the step's output is the provider's record of the agents it
    /// addressed, such as Codex's map of thread IDs to states, rather than
    /// text for a reader. The step's row and the agents' own rows already
    /// say what it did, and what the record holds for a reader, such as the
    /// model an agent started on or what it answered a wait with, is read
    /// out of it; the IDs it goes by are no reader's words.
    pub fn output_is_agent_states(&self) -> bool {
        !self.cli && self.outcome.agent_states
    }

    /// How the step went, given how its item `reported` it went: a message
    /// or a launch whose exit status a pipeline hid still failed if the CLI
    /// said so and confirmed nothing.
    ///
    /// One of several invocations stands as its own output says, rather than
    /// as the command's end does: one that confirmed itself went through
    /// though a later one failed, and one a later invocation followed has
    /// ended though the command still runs. A message that confirmed itself
    /// also went though it was the only one, and the command failed or was
    /// stopped at what came after it. One that waits for the run it began
    /// has only gone through once that run succeeded.
    pub fn status(&self, reported: ToolStatus) -> ToolStatus {
        let outcome = &self.outcome;
        let confirmed = outcome.receipt.is_some()
            || outcome.delivery.is_some()
            || outcome.run.is_some()
            || outcome.artifact.is_some()
            || !outcome.messages.is_empty();
        // An ask that was sent but answered nothing timed out waiting, as it
        // prints its receipt only once its wait ends.
        let unanswered = matches!(&self.kind, Kind::Message(message) if message.waits)
            && outcome.receipt.is_some()
            && outcome.messages.is_empty();
        let unfinished = matches!(&self.kind, Kind::Message(message) if message.waits)
            && outcome
                .run
                .as_ref()
                .is_some_and(|run| run.state != Some(crate::agent_execution::State::Succeeded));
        let reported = match self.sequence.as_ref().map(|sequenced| sequenced.progress) {
            Some(_) if unanswered => ToolStatus::Failed,
            Some(_) if confirmed => ToolStatus::Succeeded,
            Some(Progress::Passed)
                if matches!(
                    reported,
                    ToolStatus::Running | ToolStatus::Failed | ToolStatus::Stopped
                ) =>
            {
                ToolStatus::Succeeded
            }
            None if self.cli
                && confirmed
                && !unanswered
                && !unfinished
                && matches!(self.kind, Kind::Message(_))
                && matches!(reported, ToolStatus::Failed | ToolStatus::Stopped) =>
            {
                ToolStatus::Succeeded
            }
            _ => reported,
        };
        match (&self.kind, reported) {
            (Kind::Message(_) | Kind::Spawn(_) | Kind::Artifact(_), ToolStatus::Succeeded)
                if outcome.error.is_some() && !confirmed =>
            {
                ToolStatus::Failed
            }
            (_, reported) => reported,
        }
    }

    /// Whether the step reached another agent, rather than the application,
    /// a ticket, or a background shell.
    pub fn involves_agents(&self) -> bool {
        !matches!(
            self.kind,
            Kind::Plan(_)
                | Kind::Artifact(_)
                | Kind::Act(
                    Act::Sessions
                        | Act::Whoami
                        | Act::Stop { .. }
                        | Act::Output { .. }
                        | Act::Linear { .. }
                        | Act::Cli(_)
                )
        )
    }
}

/// The program name that marks a line worth lexing at all, so the common
/// command costs one substring search.
const PROGRAM: &str = "cagents";

/// Whether `line` has `cagents` as a whole word, or the last part of a path,
/// as a command would. A checkout called `cagents` puts the name in most
/// paths, which only ever continue past it.
fn names_program(line: &str) -> bool {
    line.match_indices(PROGRAM).any(|(at, _)| {
        line[at + PROGRAM.len()..]
            .chars()
            .next()
            .is_none_or(|next| next.is_whitespace() || "'\";)|&".contains(next))
    })
}

/// A shell line made of `cagents` invocations, read as what each did.
///
/// The whole line has to be those invocations: a step is labelled by what it
/// is, not by a command it contains. Around them the line may only set up
/// where and when they run (`cd`, `export`, `set`, `sleep`), feed each a
/// message the line itself holds (`cat <<EOF |`, `echo … |`, `cat file |`),
/// trim what one printed (`| tail -1`, `| jq …`), or say how one went
/// (`|| echo failed`, `echo ---`). A line that also lists a directory,
/// searches files or builds a project is a command of its own, and its row
/// says so. A `for` loop over words it spells out is its passes, one
/// invocation each.
fn cli(line: &str, output: &str) -> Vec<Coordination> {
    if !names_program(line) {
        return Vec::new();
    }
    let Some(invoked) = invocations(line) else {
        return Vec::new();
    };
    let several = invoked.len() > 1;
    // Claude Code heads a failed command's output with its exit status,
    // which no invocation printed: left in, it would pass for the first
    // one's failure and shift every later one's lines onto the one before.
    let start = exit_status_line(output);
    let ranges = if several {
        let prints: Vec<Prints> = invoked
            .iter()
            .map(|(kind, stdout)| Prints::of(kind, *stdout))
            .collect();
        printed(&invoked, &prints, &output[start..])
            .into_iter()
            .map(|range| range.start + start..range.end + start)
            .collect()
    } else {
        vec![start..output.len()]
    };
    // The last invocation to print, which the command's end is the end of.
    let last = ranges
        .iter()
        .rposition(|range| !output[range.clone()].trim().is_empty())
        .unwrap_or_default();
    invoked
        .into_iter()
        .zip(ranges)
        .enumerate()
        .map(|(at, ((mut kind, stdout), range))| {
            let printed = &output[range.clone()];
            let mut outcome = crate::control::invocation::outcome(&kind, printed);
            // What the shell printed in place of an invocation's own first
            // line, as `bash: m.md: No such file or directory` for a feed
            // it could not open, is why it did nothing.
            if several && Prints::of(&kind, stdout).headed() && outcome.error.is_none() {
                outcome.error = printed
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty() && !is_notice(line))
                    .filter(|line| !opens(&kind, line))
                    .map(str::to_owned);
            }
            crate::control::invocation::enrich(&mut kind, &outcome);
            Coordination {
                outcome,
                kind,
                subagents: Vec::new(),
                cli: true,
                sequence: several.then(|| Sequenced {
                    output: range,
                    progress: match at.cmp(&last) {
                        std::cmp::Ordering::Less => Progress::Passed,
                        std::cmp::Ordering::Equal => Progress::Last,
                        std::cmp::Ordering::Greater => Progress::Ahead,
                    },
                    hidden: stdout == Stdout::Hidden,
                }),
            }
        })
        .collect()
}

/// The length of the `Exit code N` line Claude Code heads a failed
/// command's output with, or 0.
fn exit_status_line(output: &str) -> usize {
    let (line, rest) = output.split_once('\n').unwrap_or((output, ""));
    let headed = line
        .strip_prefix("Exit code ")
        .is_some_and(|code| code.trim().parse::<i32>().is_ok());
    if headed { output.len() - rest.len() } else { 0 }
}

/// Where an invocation's standard output went.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stdout {
    /// Into the command's output, as the CLI printed it.
    Shown,
    /// Through a filter, as `| tail -1` or `| jq …`, into the output.
    Trimmed,
    /// Away from the output: into a file, `/dev/null` or another descriptor.
    Hidden,
}

/// What each `cagents` invocation of `line` does, in order, and where its
/// output went, where the line is nothing but those invocations and what
/// [`cli`] allows around them.
fn invocations(line: &str) -> Option<Vec<(Kind, Stdout)>> {
    let commands = shell::unrolled_commands(line)?;
    // Work in the background interleaves with what follows it.
    if commands.iter().any(|simple| simple.background) {
        return None;
    }
    // The commands that are part of an invocation's own pipeline: what
    // feeds it, the invocation, and what reads it.
    let mut part = vec![false; commands.len()];
    let mut kinds = Vec::new();
    for (index, simple) in commands.iter().enumerate() {
        let Some(argv) = invocation(&simple.argv) else {
            continue;
        };
        // One that may not have run reads as nothing it did.
        if simple.guarded {
            return None;
        }
        part[index] = true;
        let stdin = match &simple.stdin {
            shell::Stdin::Text(text) => Text::Inline(text.clone()),
            shell::Stdin::File(path) => Text::File(path.clone()),
            // What is piped in reaches the CLI only where it reads standard
            // input, as a message, a prompt, a ticket body or a definition
            // given as `-`; piped into anything else, or piped from
            // anything but a message the line holds, it is a command of its
            // own.
            shell::Stdin::Pipe => {
                let feeder = index.checked_sub(1)?;
                if part[feeder] || !crate::control::invocation::reads_stdin(argv) {
                    return None;
                }
                part[feeder] = true;
                let before = &commands[feeder];
                if hides_work(before) {
                    return None;
                }
                match (piped_text(before), piped_file(before)) {
                    (Some(text), _) => Text::Inline(text),
                    (None, Some(file)) => Text::File(file.to_owned()),
                    (None, None) => return None,
                }
            }
            shell::Stdin::Unknown => Text::Unseen,
        };
        let mut stdout = if simple.hides_output {
            Stdout::Hidden
        } else {
            Stdout::Shown
        };
        for (after, reader) in commands.iter().enumerate().skip(index + 1) {
            if reader.stdin != shell::Stdin::Pipe {
                break;
            }
            // Its output piped into another invocation feeds it something
            // the line does not hold.
            if invocation(&reader.argv).is_some() || !trims(reader) || hides_work(reader) {
                return None;
            }
            part[after] = true;
            if stdout == Stdout::Shown {
                stdout = if reader.hides_output {
                    Stdout::Hidden
                } else {
                    Stdout::Trimmed
                };
            }
        }
        kinds.push((
            crate::control::invocation::coordination(argv, stdin)?,
            stdout,
        ));
    }
    // What sets up, reports or passes a message along does nothing else: it
    // writes no file but one a later invocation reads, and runs nothing it
    // does not name.
    let incidental = commands
        .iter()
        .zip(&part)
        .enumerate()
        .all(|(at, (simple, &part))| {
            let read_later = |target: &String| {
                commands[at + 1..].iter().any(|later| {
                    invocation(&later.argv).is_some()
                        && (later.stdin == shell::Stdin::File(target.clone())
                            || later.argv.contains(target))
                })
            };
            part || ((sets_up(simple) || reports(simple))
                && !hides_work(simple)
                && simple.targets.iter().all(read_later))
        });
    (incidental && !kinds.is_empty()).then_some(kinds)
}

/// Whether `simple` runs something its words do not name: a substitution
/// in them, or anything [`shell::Simple::runs_hidden`] records.
fn hides_work(simple: &shell::Simple) -> bool {
    simple.runs_hidden || simple.argv.iter().any(|word| shell::substitutes(word))
}

/// How an invocation's output can be told apart from the next one's.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Prints {
    /// A first line [`opens`] recognizes, the receipt of a message that
    /// waits for nothing or the failure in its place, then any notes on how
    /// it arrives. Where the next invocation prints nothing to know it by,
    /// it takes the line after the receipt.
    Line,
    /// A first line [`opens`] recognizes, then whatever it collected.
    Headed,
    /// Nothing recognizable, from its first line until the next
    /// invocation's.
    Free,
    /// What a filter left of its output, from its first line until the
    /// next invocation's, if anything.
    Trimmed,
    /// Nothing, as its output went elsewhere, but for a failure.
    Hidden,
}

impl Prints {
    fn of(kind: &Kind, stdout: Stdout) -> Self {
        match stdout {
            Stdout::Trimmed => return Self::Trimmed,
            Stdout::Hidden => return Self::Hidden,
            Stdout::Shown => {}
        }
        match kind {
            Kind::Message(Outbound {
                kind: OutboundKind::Send | OutboundKind::Reply,
                waits: false,
                ..
            }) => Self::Line,
            Kind::Message(_)
            | Kind::Spawn(_)
            | Kind::Artifact(_)
            | Kind::Act(Act::Status { .. } | Act::Wait { .. }) => Self::Headed,
            Kind::Plan(_) | Kind::Act(_) => Self::Free,
        }
    }

    /// Whether its output begins with a line [`opens`] knows.
    fn headed(self) -> bool {
        matches!(self, Self::Line | Self::Headed)
    }
}

/// The byte range of `output` each of `invoked`, invocations run one after
/// another, printed, read off the lines each begins its output with.
/// `prints` says how each prints. An invocation the output never reached
/// has an empty range at its end.
fn printed(
    invoked: &[(Kind, Stdout)],
    prints: &[Prints],
    output: &str,
) -> Vec<std::ops::Range<usize>> {
    let count = invoked.len();
    let opens = |at: usize, line: &str| prints[at].headed() && opens(&invoked[at].0, line);
    let lines: Vec<&str> = output.split_inclusive('\n').collect();
    let asks = |at: usize| {
        prints[at].headed() && matches!(&invoked[at].0, Kind::Message(message) if message.waits)
    };
    let blank = |index: usize| {
        lines
            .get(index)
            .is_some_and(|line| line.trim_end_matches(['\n', '\r']).is_empty())
    };
    let is_message_heading =
        |line: &str| !crate::control::transcript_output::read_messages(line).is_empty();
    let blank_between_replies = |line_index: usize| {
        let Some(prev) = line_index.checked_sub(1) else {
            return false;
        };
        if !blank(prev) {
            return false;
        }
        // An empty-body reply ends on `"{heading}\n\n"` (one blank line right
        // after its heading), whereas a second reply within the same `ask`
        // after an empty body puts two blank lines between headings.
        let after_empty_body_heading = prev
            .checked_sub(1)
            .and_then(|before| lines.get(before))
            .is_some_and(|before| is_message_heading(before.trim_end_matches(['\n', '\r'])));
        !after_empty_body_heading
    };
    // An answered ask prints only its answers, each headed by who sent it,
    // optionally preceded by a cold-wake notice separated from the replies by a
    // blank line. Within one ask, each subsequent reply is also preceded by a
    // blank line (never a cold-wake notice), while the previous ask ends on a
    // non-blank body/receipt line or a single blank line after an empty-body
    // heading. A send, reply, or hidden command prints no messages of its own;
    // after an inbox or a launch, a message line stays theirs.
    let answers = |at: usize, next: usize, line_index: usize, line: &str| {
        let cold_wake = line.starts_with("Session ") && blank(line_index + 1);
        let heading = is_message_heading(line);
        next == at + 1
            && asks(next)
            && (cold_wake || heading)
            && (matches!(prints[at], Prints::Line | Prints::Hidden)
                || (asks(at) && (cold_wake || !blank_between_replies(line_index))))
    };
    let waits = |at: usize| {
        prints[at].headed()
            && matches!(
                &invoked[at].0,
                Kind::Message(Outbound {
                    kind: OutboundKind::Prompt,
                    waits: true,
                    ..
                }) | Kind::Spawn(Spawn { waits: true, .. })
            )
    };
    // The first line of an invocation that waits for its run. Where that is
    // the acceptance, how the run went is still to come and is its own too.
    let mut unsettled: Option<&str> = None;
    let mut starts = vec![output.len(); count];
    starts[0] = 0;
    let (mut at, mut opened, mut offset) = (0, false, 0);
    for (line_index, line) in lines.iter().copied().enumerate() {
        let text = line.trim_end_matches(['\n', '\r']);
        // The CLI's notices about its own diagnostics say nothing of an
        // invocation.
        if !is_notice(text) {
            // The later invocation this line begins, past any between that
            // print nothing to tell them by, which then printed nothing.
            let begun = || {
                (at + 1..count)
                    .find(|&next| opens(next, text) || prints[next].headed())
                    .filter(|&next| opens(next, text) || answers(at, next, line_index, text))
            };
            let next_is_blank = blank(line_index + 1);
            let settled = unsettled
                .is_some_and(|accepted| crate::control::transcript_output::settles(text, accepted));
            let next = match (prints[at], opened) {
                _ if settled => None,
                // Notes may follow a receipt; the next invocation's line
                // ends them, or else the line after it begins one that has
                // no line of its own to know it by. A "Session ..." line
                // followed by a blank line is an `ask` cold-wake preamble, not
                // a `send` delivery note.
                (Prints::Line, true) => begun().or_else(|| {
                    Some(at + 1).filter(|&next| {
                        !(sent_note(text) && !(text.starts_with("Session ") && next_is_blank))
                            && matches!(prints.get(next), Some(Prints::Free | Prints::Trimmed))
                    })
                }),
                // One that prints anything keeps its first line, and a
                // hidden one the failure it printed in its place.
                (Prints::Line | Prints::Headed | Prints::Free | Prints::Trimmed, false) => None,
                (Prints::Hidden, false) if text.starts_with("cagents: ") => None,
                (Prints::Hidden, false) | (_, true) => begun(),
            };
            if let Some(next) = next {
                starts[at + 1..=next].fill(offset);
                at = next;
            }
            if settled {
                unsettled = None;
            } else if next.is_some() || !opened {
                unsettled = waits(at).then_some(text);
            }
            // Whatever it prints first is its own, the line that began it or
            // what the shell printed in its place, as for a feed it could
            // not open, so the next invocation's line is not taken for it.
            opened = true;
        }
        offset += line.len();
    }
    (0..count)
        .map(|at| {
            let end = starts.get(at + 1).copied().unwrap_or(output.len());
            starts[at].min(end)..end
        })
        .collect()
}

/// Whether `line` is the CLI's notice about its own diagnostics, which
/// says nothing of an invocation.
fn is_notice(line: &str) -> bool {
    line.strip_prefix("cagents: ")
        .is_some_and(|said| NOTICES.contains(&said))
}

/// Whether `line` is one of the notes `cagents send` may print after its
/// sent line on how the message arrives (`delivery_lines` in the CLI's
/// `control::messages`), and so the send's rather than the next
/// invocation's.
fn sent_note(line: &str) -> bool {
    const NOTES: [&str; 8] = [
        "It runs as run ",
        "It ran as run ",
        "It went to agent ",
        "Run ",
        crate::control::transcript_output::CHAT_REOPENED,
        // As saved chats have it.
        "Its conversation had stopped",
        "But ",
        "Session ",
    ];
    NOTES.iter().any(|note| line.starts_with(note))
}

/// The notices the CLI prints about its own diagnostics.
const NOTICES: [&str; 2] = [
    crate::diagnostics::GAP_NOTICE,
    crate::diagnostics::FAILURE_NOTICE,
];

/// Whether `line` is the first an invocation doing `kind` prints: its
/// receipt, its run, its page, its reply in JSON or its failure.
fn opens(kind: &Kind, line: &str) -> bool {
    if line.starts_with('{') {
        return true;
    }
    // An ask whose wait timed out reports its receipt this way too.
    if let Some(said) = line.strip_prefix("cagents: ") {
        return !NOTICES.contains(&said);
    }
    match kind {
        Kind::Message(Outbound {
            kind: OutboundKind::Prompt,
            ..
        })
        | Kind::Spawn(_)
        | Kind::Act(_) => crate::control::transcript_output::read_run(line).is_some(),
        Kind::Message(_) => crate::control::transcript_output::read_sent_line(line).is_some(),
        Kind::Artifact(_) => crate::artifact::opens_shown(line),
        Kind::Plan(_) => false,
    }
}

/// The program `simple` runs, by its name rather than its path.
fn program(simple: &shell::Simple) -> &str {
    simple
        .argv
        .first()
        .and_then(|program| program.rsplit('/').next())
        .unwrap_or_default()
}

/// Whether `simple`, run before an invocation, only sets up where and when
/// it runs. `cd repo || exit 1` gives up when it cannot.
fn sets_up(simple: &shell::Simple) -> bool {
    match program(simple) {
        "cd" | "pushd" | "export" | "set" | "unset" | "sleep" | "true" | ":" => true,
        "exit" => simple.guarded,
        _ => false,
    }
}

/// Whether `simple`, reading an invocation's output through a pipe, only
/// trims, filters or formats what it printed. One that names a file to read
/// as well, as `head -50 build.log` or `jq --slurpfile seen seen.json` do,
/// or searches a directory, as `grep -r` does, reads something else.
fn trims(simple: &shell::Simple) -> bool {
    let Some(filter) = Filter::of(program(simple)) else {
        return false;
    };
    // `tee` writes its files, so they are no input.
    if filter.program == usize::MAX {
        return true;
    }
    let mut programs = filter.program;
    let mut operands = 0;
    let mut words = simple.argv[1..].iter();
    while let Some(word) = words.next() {
        if word == "--" {
            operands += words.len();
            break;
        }
        if let Some(long) = word.strip_prefix("--") {
            let (name, attached) = match long.split_once('=') {
                Some((name, _)) => (name, true),
                None => (long, false),
            };
            if filter.reads_more.contains(&name) {
                return false;
            }
            if filter.supplies_program.contains(&name) {
                programs = 0;
            }
            let values = filter
                .long
                .iter()
                .find(|(option, _)| *option == name)
                .map_or(0, |(_, values)| *values);
            for _ in 0..values.saturating_sub(usize::from(attached)) {
                words.next();
            }
            continue;
        }
        if let Some(cluster) = word.strip_prefix('-').filter(|cluster| !cluster.is_empty()) {
            // `-ne PATTERN`, `-n5`, `-eerror`: a short option taking a value
            // takes the rest of its word, or the next word.
            for (at, option) in cluster.char_indices() {
                if filter
                    .reads_more
                    .contains(&&cluster[at..at + option.len_utf8()])
                {
                    return false;
                }
                if !filter.short.contains(option) {
                    continue;
                }
                if filter.supplies_program.contains(&&cluster[at..at + 1]) {
                    programs = 0;
                }
                if at + option.len_utf8() == cluster.len() {
                    words.next();
                }
                break;
            }
            continue;
        }
        operands += 1;
    }
    operands <= programs
}

/// How a program that filters its input reads its command line.
struct Filter {
    /// How many operands are its program (a pattern, a script, a filter)
    /// rather than files to read; `usize::MAX` for one whose operands are
    /// files it writes.
    program: usize,
    /// Short options that take a value.
    short: &'static str,
    /// Long options that take values, and how many.
    long: &'static [(&'static str, usize)],
    /// Options, short or long, that give the program, so no operand does.
    supplies_program: &'static [&'static str],
    /// Options, short or long, that read input besides the piped output: a
    /// file of data, or a directory searched in place of standard input.
    reads_more: &'static [&'static str],
}

impl Filter {
    fn of(program: &str) -> Option<Self> {
        let filter = |program, short, long, supplies_program| Self {
            program,
            short,
            long,
            supplies_program,
            reads_more: &[],
        };
        Some(match program {
            "tee" => filter(usize::MAX, "", &[], &[]),
            "head" | "tail" => filter(0, "nc", &[("lines", 1), ("bytes", 1)], &[]),
            "wc" | "cat" | "less" | "more" => filter(0, "", &[], &[]),
            "nl" => filter(
                0,
                "bdfhilnsvw",
                &[
                    ("body-numbering", 1),
                    ("section-delimiter", 1),
                    ("footer-numbering", 1),
                    ("header-numbering", 1),
                    ("line-increment", 1),
                    ("join-blank-lines", 1),
                    ("number-format", 1),
                    ("number-separator", 1),
                    ("starting-line-number", 1),
                    ("number-width", 1),
                ],
                &[],
            ),
            "sort" => filter(
                0,
                "ktoST",
                &[
                    ("key", 1),
                    ("field-separator", 1),
                    ("output", 1),
                    ("buffer-size", 1),
                ],
                &[],
            ),
            "uniq" => filter(
                0,
                "fsw",
                &[("skip-fields", 1), ("skip-chars", 1), ("check-chars", 1)],
                &[],
            ),
            "fold" => filter(0, "w", &[("width", 1)], &[]),
            "column" => filter(
                0,
                "scoNRWTEHOnl",
                &[
                    ("separator", 1),
                    ("output-separator", 1),
                    ("output-width", 1),
                    ("table-columns", 1),
                    ("table-right", 1),
                    ("table-wrap", 1),
                    ("table-truncate", 1),
                    ("table-noextreme", 1),
                    ("table-hide", 1),
                    ("table-order", 1),
                    ("table-name", 1),
                    ("table-columns-limit", 1),
                ],
                &[],
            ),
            "cut" => filter(
                0,
                "dfcb",
                &[
                    ("delimiter", 1),
                    ("fields", 1),
                    ("characters", 1),
                    ("bytes", 1),
                ],
                &[],
            ),
            "tr" => filter(2, "", &[], &[]),
            // With no file, `grep -r` searches the working directory, not
            // what it is piped.
            "grep" | "egrep" | "fgrep" => Self {
                reads_more: &["r", "R", "recursive", "dereference-recursive"],
                ..filter(
                    1,
                    "efmABCd",
                    &[
                        ("regexp", 1),
                        ("file", 1),
                        ("max-count", 1),
                        ("after-context", 1),
                        ("before-context", 1),
                        ("context", 1),
                        ("label", 1),
                    ],
                    &["e", "f", "regexp", "file"],
                )
            },
            // Piped input with no path, `rg` searches that input.
            "rg" => filter(
                1,
                "efmABCgtTrM",
                &[
                    ("regexp", 1),
                    ("file", 1),
                    ("max-count", 1),
                    ("after-context", 1),
                    ("before-context", 1),
                    ("context", 1),
                    ("glob", 1),
                    ("iglob", 1),
                    ("type", 1),
                    ("type-not", 1),
                    ("replace", 1),
                    ("max-columns", 1),
                ],
                &["e", "f", "regexp", "file"],
            ),
            "sed" => filter(
                1,
                "ef",
                &[("expression", 1), ("file", 1)],
                &["e", "f", "expression", "file"],
            ),
            "awk" => filter(
                1,
                "Fvf",
                &[("field-separator", 1), ("assign", 1), ("file", 1)],
                &["f", "file"],
            ),
            // `--slurpfile` and `--rawfile` bind a file's contents.
            "jq" => Self {
                reads_more: &["slurpfile", "rawfile"],
                ..filter(
                    1,
                    "fL",
                    &[("arg", 2), ("argjson", 2), ("indent", 1), ("from-file", 1)],
                    &["f", "from-file"],
                )
            },
            _ => return None,
        })
    }
}

/// Whether `simple`, piped into an invocation, is `cat` of one file: the
/// message is that file, as `< file` would give it.
fn piped_file(simple: &shell::Simple) -> Option<&str> {
    match simple.argv.as_slice() {
        [_, file] if program(simple) == "cat" && !file.starts_with('-') => Some(file),
        _ => None,
    }
}

/// Whether `simple`, run after an invocation's pipeline, only reports how it
/// went, as `|| echo failed` or `; echo "exit $?"` do.
fn reports(simple: &shell::Simple) -> bool {
    matches!(program(simple), "echo" | "printf" | "true" | ":")
}

/// `argv` from the `cagents` word on, past the wrappers that only change how
/// it runs: `env`, `timeout`, `command`, `exec`, `nohup`, `time`.
fn invocation(argv: &[String]) -> Option<&[String]> {
    let mut rest = argv;
    loop {
        let (program, arguments) = rest.split_first()?;
        match program.rsplit('/').next()? {
            PROGRAM => return Some(rest),
            "command" | "exec" | "nohup" | "time" => rest = arguments,
            "env" => {
                let skip = arguments
                    .iter()
                    .take_while(|word| word.starts_with('-') || word.contains('='))
                    .count();
                rest = &arguments[skip..];
            }
            "timeout" => {
                // Options, then the duration.
                let options = arguments
                    .iter()
                    .take_while(|word| word.starts_with('-'))
                    .count();
                rest = arguments.get(options + 1..)?;
            }
            _ => return None,
        }
    }
}

/// What the command before a pipe writes, where the line itself holds it:
/// `cat` of a heredoc, an `echo` of literal words, or a `printf` of a
/// format with no conversions or of `%s` words.
fn piped_text(before: &shell::Simple) -> Option<String> {
    let (program, arguments) = before.argv.split_first()?;
    match (program.as_str(), arguments) {
        ("cat", []) => match &before.stdin {
            shell::Stdin::Text(text) => Some(text.clone()),
            _ => None,
        },
        ("echo", words) => {
            // Bash's `echo` takes `-n`, `-e` and `-E` together, and prints
            // any other word, dashes and all.
            let flags = words
                .iter()
                .take_while(|word| {
                    word.strip_prefix('-').is_some_and(|flags| {
                        !flags.is_empty() && flags.chars().all(|flag| "neE".contains(flag))
                    })
                })
                .count();
            let (flags, words) = words.split_at(flags);
            let set = |flag| flags.iter().any(|word| word.contains(flag));
            let mut text = words.join(" ");
            if set('e') {
                text = unescaped(&text);
            }
            if !set('n') {
                text.push('\n');
            }
            Some(text)
        }
        // A format reused for each word: `%s\n` writes a line per word.
        ("printf", [format, words @ ..]) if format == "%s\\n" => {
            Some(words.iter().map(|word| format!("{word}\n")).collect())
        }
        ("printf", [format, words @ ..]) if format == "%s" => Some(words.concat()),
        // A format alone is written with its escapes read, where it
        // converts nothing.
        ("printf", [format]) if !format.replace("%%", "").contains('%') => {
            Some(unescaped(format).replace("%%", "%"))
        }
        _ => None,
    }
}

/// `text` with the backslash escapes `printf` and `echo -e` read.
fn unescaped(text: &str) -> String {
    let mut read = String::with_capacity(text.len());
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            read.push(character);
            continue;
        }
        match characters.next() {
            Some('n') => read.push('\n'),
            Some('t') => read.push('\t'),
            Some('r') => read.push('\r'),
            Some(escaped @ ('\\' | '"' | '\'')) => read.push(escaped),
            Some(other) => {
                read.push('\\');
                read.push(other);
            }
            None => read.push('\\'),
        }
    }
    read
}

/// A provider's own coordination tools.
fn native(
    provider: Provider,
    id: &str,
    name: &str,
    input: &str,
    output: &str,
) -> Option<Coordination> {
    match provider {
        Provider::Claude => claude(id, name, input, output),
        Provider::Codex => codex(name, input, output),
        Provider::Omp => omp(name, input, output),
        Provider::Antigravity => antigravity(id, name, input),
        Provider::Muse => muse(id, name, input, output),
        Provider::OpenCode | Provider::Vibe => None,
    }
}

const ANTIGRAVITY_SUBAGENT: &str = "invoke_subagent";
const ANTIGRAVITY_MESSAGE: &str = "send_message";
const ANTIGRAVITY_MANAGE: &str = "manage_subagents";

fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn claude(id: &str, name: &str, input: &str, output: &str) -> Option<Coordination> {
    let input: Value = serde_json::from_str(input).ok()?;
    let mut subagents = Vec::new();
    let mut outcome = Outcome::default();
    let kind =
        match name {
            // `Task` is the tool's name before Claude Code renamed it.
            "Agent" | "Task" => {
                // The tool call's ID is the subagent's: Claude reports its
                // progress under the call that started it.
                subagents.push(id.to_owned());
                // Claude Code may background an agent it was not asked to, and
                // says so in place of a report.
                let waits = input["run_in_background"].as_bool() != Some(true)
                    && !output.trim_start().starts_with("Async agent launched");
                // A foreground agent's result is its report. A background one's
                // is the harness acknowledging the launch, and its report comes
                // later as a delivery of its own.
                if waits && let Some(result) = claude_report(output) {
                    outcome.run = Some(Run {
                        agent: String::new(),
                        state: None,
                        timed_out: false,
                        result,
                        ..Run::default()
                    });
                }
                Kind::Spawn(Spawn {
                    agents: vec![Delegate {
                        name: field(&input, "name").into(),
                        kind: field(&input, "subagent_type").into(),
                        description: field(&input, "description").into(),
                        prompt: Text::Inline(field(&input, "prompt").into()),
                    }],
                    model: field(&input, "model").into(),
                    waits,
                    ..Spawn::default()
                })
            }
            "SendMessage" => {
                let to = field(&input, "to");
                let result = claude_sent(output);
                outcome.delivery = result.delivery;
                outcome.error = result.error;
                // The agent the result pinned is the one it reached, whatever
                // name the call gave it. Every teammate (`*`) and another
                // session (`uds:…`) are none of this conversation's agents.
                subagents.extend(result.agent.or_else(|| {
                    (!to.is_empty() && to != "*" && !to.contains(':')).then(|| to.into())
                }));
                Kind::Message(Outbound {
                    kind: OutboundKind::Send,
                    to: to.into(),
                    body: Text::Inline(match &input["message"] {
                        Value::String(text) => text.clone(),
                        Value::Null => String::new(),
                        // A structured protocol message, such as a shutdown request.
                        other => other.to_string(),
                    }),
                    summary: field(&input, "summary").into(),
                    waits: false,
                })
            }
            "SubagentHandback" => Kind::Message(Outbound {
                kind: OutboundKind::Report,
                to: String::new(),
                body: Text::Inline(field(&input, "message").into()),
                summary: String::new(),
                waits: false,
            }),
            // A background agent's task is its agent ID, so the task may be
            // one of this conversation's agents as well as a shell.
            "TaskStop" | "KillShell" => {
                let task: String = ["task_id", "shell_id"]
                    .into_iter()
                    .map(|key| field(&input, key))
                    .find(|task| !task.is_empty())
                    .unwrap_or_default()
                    .into();
                subagents.extend((!task.is_empty()).then(|| task.clone()));
                Kind::Act(Act::Stop { task })
            }
            "TaskOutput" => {
                let task: String = field(&input, "task_id").into();
                subagents.extend((!task.is_empty()).then(|| task.clone()));
                Kind::Act(Act::Output { task })
            }
            // The daemon gives an answered plan the plan it proposed, where
            // the model's call left it out, and how it was answered.
            "ExitPlanMode" => Kind::Plan(Plan::of(field(&input, "plan"), output)),
            _ => return None,
        };
    Some(Coordination {
        kind,
        outcome,
        subagents,
        cli: false,
        sequence: None,
    })
}

/// What Claude Code's `SendMessage` result says of a message.
#[derive(Default)]
struct Sent {
    delivery: Option<Delivery>,
    error: Option<String>,
    /// The agent ID of the agent it reached.
    agent: Option<String>,
}

/// `SendMessage` answers with JSON: whether it went, a sentence on how, and
/// the agent it went to, as `{"success":true,"message":"Message queued for
/// delivery to reviewer at its next tool round.","pin":{"id":"a03…",
/// "name":"reviewer"}}`. Nothing is read from a result in another shape.
fn claude_sent(output: &str) -> Sent {
    let Ok(result) = serde_json::from_str::<Value>(output.trim()) else {
        return Sent::default();
    };
    let said = field(&result, "message");
    let agent = ["resumedAgentId", "revivedAgentId"]
        .into_iter()
        .map(|key| field(&result, key))
        .chain([field(&result["pin"], "id")])
        .find(|agent| !agent.is_empty())
        .map(str::to_owned);
    match result["success"].as_bool() {
        Some(true) => Sent {
            delivery: Some(
                if result["resumedAgentId"].is_string()
                    || result["revivedAgentId"].is_string()
                    || said.starts_with("Resuming agent")
                {
                    Delivery::Resumed
                } else if said.contains("inbox") {
                    Delivery::Inbox
                } else if said.contains("queued") {
                    Delivery::Queued
                } else {
                    Delivery::Sent
                },
            ),
            error: None,
            agent,
        },
        Some(false) => Sent {
            delivery: None,
            // Its first line; the rest tells the model what to try next.
            error: Some(
                said.lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .unwrap_or("Claude did not send it")
                    .to_owned(),
            ),
            agent,
        },
        None => Sent::default(),
    }
}

/// A foreground agent's report, without the usage Claude Code appends to it.
/// `None` where the agent handed its report back as a message instead, which
/// the transcript shows as a delivery of its own.
fn claude_report(output: &str) -> Option<String> {
    let report = match output.rfind("agentId: ") {
        Some(0) => "",
        Some(at) if output[..at].ends_with('\n') => &output[..at],
        _ => output,
    }
    .trim();
    let handed_back = report.starts_with("This agent's report was delivered to you as a message");
    (!report.is_empty() && !handed_back).then(|| report.to_owned())
}

/// Codex reports a collaboration call with its prompt as the input and, as
/// the output, the state of every agent it addressed keyed by thread ID,
/// which is also the ID its subagents are listed under. A spawn its second
/// multi-agent version recorded has no prompt to show, as Codex keeps it
/// encrypted, and its one agent's state is what Codex said of the agent it
/// started: its path, model and reasoning effort.
fn codex(name: &str, input: &str, output: &str) -> Option<Coordination> {
    let states = serde_json::from_str::<Value>(output).ok();
    let receivers: Vec<String> = states
        .as_ref()
        .and_then(|states| states.as_object().map(|map| map.keys().cloned().collect()))
        .unwrap_or_default();
    let started = match (&states, receivers.as_slice()) {
        (Some(states), [only]) => &states[only],
        _ => &Value::Null,
    };
    // Whom a message went to, by the path Codex's second version gives the
    // agent, where that is all the step says of it: an agent this
    // conversation lists goes by its own name, and the root agent is the
    // conversation a subagent works for.
    let to = match started["agentPath"].as_str() {
        Some(path) if path.trim_matches('/') == "root" => "the main conversation".to_owned(),
        Some(path) => super::codex_agent_task(path).unwrap_or_else(|| receivers.join(", ")),
        None => receivers.join(", "),
    };
    // What each agent a wait ended on last said, which is what Codex handed
    // the model: its final answer, where it finished.
    let answers = match name {
        "wait" => states
            .as_ref()
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(agent, state)| {
                let said = state["message"].as_str()?.trim();
                (!said.is_empty()).then(|| Received {
                    id: agent.clone(),
                    from: agent.clone(),
                    body: said.to_owned(),
                })
            })
            .collect(),
        _ => Vec::new(),
    };
    let kind = match name {
        "spawnAgent" | "spawn_agent" => Kind::Spawn(Spawn {
            agents: vec![Delegate {
                name: String::new(),
                kind: String::new(),
                description: started["agentPath"]
                    .as_str()
                    .and_then(super::codex_agent_task)
                    .unwrap_or_default(),
                prompt: Text::Inline(input.into()),
            }],
            model: field(started, "model").into(),
            effort: field(started, "reasoningEffort").into(),
            ..Spawn::default()
        }),
        "sendInput" | "send_input" => Kind::Message(Outbound {
            kind: OutboundKind::Prompt,
            to: to.clone(),
            body: Text::Inline(input.into()),
            summary: String::new(),
            waits: false,
        }),
        "wait" => Kind::Act(Act::Wait {
            agents: receivers.clone(),
        }),
        "closeAgent" | "close_agent" => Kind::Act(Act::Close {
            agents: receivers.clone(),
        }),
        "resumeAgent" | "resume_agent" => Kind::Act(Act::Resume {
            agents: receivers.clone(),
        }),
        // A message for an agent to read, where `sendInput` hands it its next
        // turn's prompt.
        "sendMessage" => Kind::Message(Outbound {
            kind: OutboundKind::Send,
            to: to.clone(),
            body: Text::Inline(input.into()),
            summary: String::new(),
            waits: false,
        }),
        "followupTask" => Kind::Message(Outbound {
            kind: OutboundKind::Prompt,
            to,
            body: Text::Inline(input.into()),
            summary: String::new(),
            waits: false,
        }),
        "interruptAgent" => Kind::Act(Act::Interrupt {
            agent: receivers.join(", "),
        }),
        "listAgents" => Kind::Act(Act::Agents),
        _ => return None,
    };
    // What a wait or the like reported, where Codex left no map, is still
    // no reader's words.
    let agent_states = states.as_ref().is_some_and(Value::is_object)
        || matches!(
            kind,
            Kind::Act(
                Act::Wait { .. }
                    | Act::Close { .. }
                    | Act::Resume { .. }
                    | Act::Interrupt { .. }
                    | Act::Agents
            )
        );
    // Why an agent the call reached failed, where Codex said, which is the
    // one thing in the map a reader should see. A wait collects it as the
    // agent's last words instead, and says apart from them why the wait
    // itself failed. A call that failed before it reached any leaves its
    // reason in the map's place, which a map too long to be kept whole isn't.
    let wait = name == "wait";
    let unreached = (agent_states && states.is_none() && !output.trim_start().starts_with('{'))
        .then_some(output);
    let agent_error = states
        .as_ref()
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|states| states.values())
        .filter(|state| {
            wait || matches!(
                state["status"]
                    .as_str()
                    .or_else(|| state["status"]["type"].as_str()),
                Some("errored" | "failed" | "notFound" | "systemError")
            )
        })
        // One line, as a failure's reason is, however many agents failed.
        .filter_map(|state| state[if wait { "waitError" } else { "message" }].as_str())
        .chain(unreached)
        .map(|said| said.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|said| !said.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    Some(Coordination {
        kind,
        outcome: Outcome {
            messages: answers,
            agent_states,
            agent_error: (!agent_error.is_empty()).then_some(agent_error),
            ..Outcome::default()
        },
        subagents: receivers,
        cli: false,
        sequence: None,
    })
}

/// OMP's `task` starts one agent per entry of `tasks`, each under its own
/// name, beside a `context` they all share.
fn omp(name: &str, input: &str, output: &str) -> Option<Coordination> {
    match name {
        "task" => {}
        "hub" => return omp_hub(input, output),
        _ => return None,
    }
    let input: Value = serde_json::from_str(input).ok()?;
    let delegate = |task: &Value| Delegate {
        name: field(task, "name").into(),
        kind: field(task, "agent").into(),
        description: field(task, "description").into(),
        prompt: Text::Inline(field(task, "task").into()),
    };
    let mut agents: Vec<Delegate> = match input["tasks"].as_array() {
        Some(tasks) => tasks.iter().map(delegate).collect(),
        None if input["task"].is_string() => vec![delegate(&input)],
        None => return None,
    };
    // A job is listed under the name it was given. That name is its ID,
    // which its tab does not go by: it goes by its description, else its
    // type, and so does the step that started it.
    let subagents = agents
        .iter_mut()
        .filter(|agent| !agent.name.is_empty())
        .map(|agent| std::mem::take(&mut agent.name))
        .collect();
    let mut spawn = Spawn {
        agents,
        brief: field(&input, "context").into(),
        model: field(&input, "model").into(),
        ..Spawn::default()
    };
    // `i` is the intent OMP's tool calls carry, its summary of the call.
    if let [only] = spawn.agents.as_mut_slice()
        && only.description.is_empty()
    {
        only.description = field(&input, "i").into();
    }
    Some(Coordination {
        kind: Kind::Spawn(spawn),
        outcome: Outcome::default(),
        subagents,
        cli: false,
        sequence: None,
    })
}

/// OMP's `hub` is how its agents reach each other, and also how one runs and
/// watches processes. Only what it does with agents is read here.
fn omp_hub(input: &str, output: &str) -> Option<Coordination> {
    let input: Value = serde_json::from_str(input).ok()?;
    let mut outcome = Outcome::default();
    let (kind, subagents) = match field(&input, "op") {
        // Addressed by `name`, it types into a running process.
        "send" if !field(&input, "to").is_empty() => {
            let to = field(&input, "to");
            outcome.delivery = omp_receipts(output, &mut outcome.error);
            let waits = input["await"] == true;
            if waits && let Some((from, body)) = omp_reply(output) {
                outcome.messages.push(Received {
                    id: String::new(),
                    from: from.into(),
                    body: super::omp_task_result::relayed(body),
                });
            }
            let everyone = to == "all";
            let kind = Kind::Message(Outbound {
                kind: if waits {
                    OutboundKind::Ask
                } else {
                    OutboundKind::Send
                },
                to: match to {
                    "Main" => "parent",
                    "all" => "*",
                    agent => agent,
                }
                .into(),
                body: Text::Inline(field(&input, "message").into()),
                summary: String::new(),
                waits,
            });
            let agents = if everyone || to == "Main" {
                Vec::new()
            } else {
                vec![to.to_owned()]
            };
            (kind, agents)
        }
        "wait" if field(&input, "name").is_empty() => {
            let ended = super::omp_task_result::completed(output).unwrap_or_default();
            let mut agents: Vec<String> = match input["ids"].as_array() {
                Some(ids) => ids
                    .iter()
                    .filter_map(Value::as_str)
                    // A shell command's job, which is no agent.
                    .filter(|id| !id.starts_with("bg_"))
                    .map(str::to_owned)
                    .collect(),
                None => Some(field(&input, "from"))
                    .filter(|from| !from.is_empty())
                    .map(str::to_owned)
                    .into_iter()
                    .collect(),
            };
            if agents.is_empty() {
                agents = ended
                    .iter()
                    .filter(|job| job.agent)
                    .map(|job| job.id.into())
                    .collect();
            }
            let silent = ended.iter().any(|job| job.body.is_empty());
            outcome.messages = ended
                .into_iter()
                .filter(|job| !job.body.is_empty())
                .map(|job| Received {
                    id: job.id.into(),
                    // A command goes by its first line.
                    from: job.label.lines().next().unwrap_or(job.id).into(),
                    body: job.body,
                })
                .collect();
            if let Some(message) = omp_message(output) {
                if agents.is_empty() {
                    agents.push(message.from.clone());
                }
                outcome.messages.push(message);
            }
            // It may have waited for commands alone.
            if agents.is_empty() {
                return None;
            }
            // What came back is said by the messages read out of it, and the
            // agents' own rows say which still run. No row says so of any
            // other job, or that one ended without a word.
            let others_run = output.lines().any(|line| {
                line.starts_with("- `") && line.contains("] — ") && !line.contains("` [task] — ")
            });
            outcome.agent_states = !outcome.messages.is_empty() && !others_run && !silent;
            (
                Kind::Act(Act::Wait {
                    agents: agents.clone(),
                }),
                agents,
            )
        }
        "list" => (Kind::Act(Act::Agents), Vec::new()),
        "inbox" => (Kind::Act(Act::Inbox { waits: false }), Vec::new()),
        _ => return None,
    };
    Some(Coordination {
        kind,
        outcome,
        subagents,
        cli: false,
        sequence: None,
    })
}

/// What `hub` said became of a message, a line for each agent it was for:
/// `- Parser: injected`, or `- Parser: failed — why`, which goes to `error`
/// where it reached none of them.
fn omp_receipts(output: &str, error: &mut Option<String>) -> Option<Delivery> {
    let mut failure = None;
    // What follows an empty line is an answer.
    for line in output.lines().take_while(|line| !line.is_empty()) {
        let Some((_, receipt)) = line
            .strip_prefix("- ")
            .and_then(|line| line.split_once(": "))
        else {
            continue;
        };
        match receipt.strip_prefix("failed") {
            Some(reason) => {
                failure.get_or_insert(reason.trim_start_matches([' ', '—']));
            }
            None => {
                return Some(match receipt {
                    "queued" => Delivery::Queued,
                    "revived" => Delivery::Resumed,
                    _ => Delivery::Sent,
                });
            }
        }
    }
    *error = failure.map(|reason| match reason {
        "" => "It wasn't delivered.".into(),
        reason => reason.into(),
    });
    None
}

/// The answer an awaited message got, and who gave it.
fn omp_reply(output: &str) -> Option<(&str, &str)> {
    let (_, answer) = output.split_once("\nReply from ")?;
    let (from, body) = answer.split_once(":\n")?;
    (!from.contains('\n')).then_some((from, body.trim()))
}

/// The message a wait ended on, as `[a1b2] Parser (reply to c3d4): Done.`
fn omp_message(output: &str) -> Option<Received> {
    let (id, rest) = output.strip_prefix('[')?.split_once("] ")?;
    let (from, body) = rest.split_once(": ")?;
    let from = from
        .split_once(" (reply to ")
        .map_or(from, |(from, _)| from);
    (!id.contains(char::is_whitespace) && !from.contains(char::is_whitespace)).then(|| Received {
        id: id.into(),
        from: from.into(),
        body: super::omp_task_result::relayed(body),
    })
}

/// Antigravity's `invoke_subagent` starts one subagent in the `Role` it
/// names, and its call ends once the subagent has started: the subagent's
/// own state is how the step stands. The ACP adapter lists the subagent
/// under the step's ID.
fn antigravity(id: &str, name: &str, input: &str) -> Option<Coordination> {
    let input: Value = serde_json::from_str(input).ok()?;
    match antigravity_tool(name) {
        ANTIGRAVITY_SUBAGENT => {}
        ANTIGRAVITY_MESSAGE => return antigravity_message(&input),
        ANTIGRAVITY_MANAGE => return antigravity_managed(&input),
        _ => return None,
    }
    let model = field(&input, "Model");
    Some(Coordination {
        kind: Kind::Spawn(Spawn {
            agents: vec![Delegate {
                name: String::new(),
                kind: field(&input, "Role").trim().into(),
                description: String::new(),
                prompt: Text::Inline(field(&input, "Prompt").trim().into()),
            }],
            model: if model == "inherit" { "" } else { model }.into(),
            ..Spawn::default()
        }),
        outcome: Outcome::default(),
        subagents: vec![id.to_owned()],
        cli: false,
        sequence: None,
    })
}

/// A message one of Antigravity's agents sends another. The chat names those
/// it lists by its own ID for them; any other keeps its conversation's.
fn antigravity_message(input: &Value) -> Option<Coordination> {
    let to = field(input, "Recipient").trim();
    let body = field(input, "Message").trim();
    if body.is_empty() {
        return None;
    }
    let agent = to.contains(':') || uuid::Uuid::try_parse(to).is_ok();
    Some(Coordination {
        kind: Kind::Message(Outbound {
            kind: OutboundKind::Send,
            to: to.into(),
            body: Text::Inline(body.into()),
            summary: String::new(),
            waits: false,
        }),
        outcome: Outcome::default(),
        subagents: agent.then(|| to.to_owned()).into_iter().collect(),
        cli: false,
        sequence: None,
    })
}

/// What Antigravity's `manage_subagents` did, whose output is its record of
/// the agents.
fn antigravity_managed(input: &Value) -> Option<Coordination> {
    let agents: Vec<String> = input["ConversationIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let (act, subagents) = match field(input, "Action") {
        "list" | "list_peers" => (Act::Agents, Vec::new()),
        "kill" => (
            Act::Close {
                agents: agents.clone(),
            },
            agents,
        ),
        "kill_all" => (Act::Close { agents: Vec::new() }, Vec::new()),
        _ => return None,
    };
    Some(Coordination {
        kind: Kind::Act(act),
        outcome: Outcome {
            agent_states: true,
            ..Outcome::default()
        },
        subagents,
        cli: false,
        sequence: None,
    })
}

/// Muse 1.5.5's subagent and peer-session coordination tools.
fn muse(id: &str, name: &str, input: &str, output: &str) -> Option<Coordination> {
    let input: Value = serde_json::from_str(input).ok()?;
    let parsed_output = serde_json::from_str::<Value>(output.trim()).ok();
    let mut subagents = Vec::new();
    let mut outcome = Outcome::default();

    let push_unique = |list: &mut Vec<String>, candidate: &str| {
        let candidate = candidate.trim();
        if !candidate.is_empty() && !list.iter().any(|existing| existing == candidate) {
            list.push(candidate.to_owned());
        }
    };
    let first_non_empty = |value: &Value, keys: &[&str]| -> String {
        keys.iter()
            .map(|key| field(value, key).trim())
            .find(|text| !text.is_empty())
            .unwrap_or_default()
            .to_owned()
    };

    let kind = match name {
        "subagent_spawn" | "Agent" => {
            push_unique(&mut subagents, id);
            if let Some(out) = &parsed_output {
                for key in ["subagent_id", "agent_path"] {
                    push_unique(&mut subagents, field(out, key));
                }
            }
            let task_name = first_non_empty(&input, &["task_name", "name"]);
            let agent_kind = first_non_empty(&input, &["subagent_type", "role"]);
            let description = field(&input, "description").trim().to_owned();
            let prompt_text = first_non_empty(&input, &["objective", "prompt"]);
            Kind::Spawn(Spawn {
                agents: vec![Delegate {
                    name: task_name,
                    kind: agent_kind,
                    description,
                    prompt: Text::Inline(prompt_text),
                }],
                model: field(&input, "model").trim().into(),
                waits: false,
                ..Spawn::default()
            })
        }
        "subagent_send_message" => {
            let to = first_non_empty(&input, &["subagent_id", "agent_path"]);
            let body = first_non_empty(&input, &["message", "body", "text"]);
            if body.is_empty() {
                return None;
            }
            push_unique(&mut subagents, field(&input, "subagent_id"));
            push_unique(&mut subagents, field(&input, "agent_path"));
            if let Some(out) = &parsed_output {
                push_unique(&mut subagents, field(out, "subagent_id"));
                push_unique(&mut subagents, field(out, "agent_path"));
                muse_delivery_outcome(out, &mut outcome);
            }
            Kind::Message(Outbound {
                kind: OutboundKind::Prompt,
                to,
                body: Text::Inline(body),
                summary: String::new(),
                waits: false,
            })
        }
        "subagent_wait" | "subagent_read_result" => {
            let mut agents = Vec::new();
            for key in ["subagent_id", "agent_path"] {
                push_unique(&mut agents, field(&input, key));
                push_unique(&mut subagents, field(&input, key));
            }
            if let Some(out) = &parsed_output {
                for key in ["subagent_id", "agent_path"] {
                    push_unique(&mut subagents, field(out, key));
                    if agents.is_empty() {
                        push_unique(&mut agents, field(out, key));
                    }
                }
                let fallback_from = agents.first().cloned().unwrap_or_default();
                muse_wait_messages(out, &fallback_from, &mut outcome);
                outcome.agent_states = out.is_object();
            } else {
                let text = output.trim();
                if !text.is_empty() {
                    let from = agents.first().cloned().unwrap_or_default();
                    outcome.messages.push(Received {
                        id: from.clone(),
                        from,
                        body: text.to_owned(),
                    });
                }
            }
            Kind::Act(Act::Wait { agents })
        }
        "subagent_status" => {
            let mut agents = Vec::new();
            for key in ["subagent_id", "agent_path"] {
                push_unique(&mut agents, field(&input, key));
                push_unique(&mut subagents, field(&input, key));
            }
            outcome.agent_states = true;
            Kind::Act(if agents.is_empty() {
                Act::Agents
            } else {
                Act::Status { agents }
            })
        }
        "subagent_cancel" => {
            let mut agents = Vec::new();
            for key in ["subagent_id", "agent_path"] {
                push_unique(&mut agents, field(&input, key));
                push_unique(&mut subagents, field(&input, key));
            }
            outcome.agent_states = true;
            Kind::Act(Act::Close { agents })
        }
        "send_session_message" => {
            let to = first_non_empty(
                &input,
                &[
                    "target_session_id",
                    "session_id",
                    "to",
                    "recipient",
                    "target",
                ],
            );
            let body = first_non_empty(&input, &["message", "body", "text", "content"]);
            if body.is_empty() {
                return None;
            }
            let waits =
                input["wait"].as_bool() == Some(true) || input["await"].as_bool() == Some(true);
            if let Some(out) = &parsed_output {
                muse_delivery_outcome(out, &mut outcome);
            }
            Kind::Message(Outbound {
                kind: if waits {
                    OutboundKind::Ask
                } else {
                    OutboundKind::Send
                },
                to,
                body: Text::Inline(body),
                summary: field(&input, "summary").trim().into(),
                waits,
            })
        }
        "list_peer_sessions" => Kind::Act(Act::Sessions),
        _ => return None,
    };

    Some(Coordination {
        kind,
        outcome,
        subagents,
        cli: false,
        sequence: None,
    })
}

fn muse_delivery_outcome(output: &Value, outcome: &mut Outcome) {
    if let Some(error) = ["error", "reason"]
        .into_iter()
        .map(|key| field(output, key).trim())
        .find(|text| !text.is_empty())
        && output["ok"].as_bool() != Some(true)
        && output["success"].as_bool() != Some(true)
    {
        outcome.error = Some(error.to_owned());
        return;
    }
    let status = ["status", "delivery", "state"]
        .into_iter()
        .map(|key| field(output, key).trim())
        .find(|text| !text.is_empty())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if status.contains("queue") {
        outcome.delivery = Some(Delivery::Queued);
    } else if status.contains("resum") || status.contains("reviv") {
        outcome.delivery = Some(Delivery::Resumed);
    } else if status.contains("inbox") {
        outcome.delivery = Some(Delivery::Inbox);
    } else if status.contains("deliver")
        || status.contains("sent")
        || status.contains("accept")
        || status.contains("inject")
        || output["ok"].as_bool() == Some(true)
        || output["success"].as_bool() == Some(true)
    {
        outcome.delivery = Some(Delivery::Sent);
    }
}

fn muse_wait_messages(output: &Value, fallback_from: &str, outcome: &mut Outcome) {
    let push_entry = |entry: &Value, fallback: &str, outcome: &mut Outcome| {
        let from = ["task_name", "subagent_id", "agent_path"]
            .into_iter()
            .map(|key| field(entry, key).trim())
            .find(|text| !text.is_empty())
            .unwrap_or(fallback);
        let id = ["subagent_id", "agent_path"]
            .into_iter()
            .map(|key| field(entry, key).trim())
            .find(|text| !text.is_empty())
            .unwrap_or(from);
        if let Some(body) = ["final_answer", "result", "summary", "answer", "message"]
            .into_iter()
            .map(|key| field(entry, key).trim())
            .find(|text| !text.is_empty())
        {
            outcome.messages.push(Received {
                id: id.to_owned(),
                from: from.to_owned(),
                body: body.to_owned(),
            });
        }
        let error = field(entry, "error").trim();
        if outcome.agent_error.is_none() && !error.is_empty() {
            outcome.agent_error = Some(error.to_owned());
        }
    };

    if let Some(results) = output["results"].as_array() {
        for entry in results {
            push_entry(entry, fallback_from, outcome);
        }
    } else {
        push_entry(output, fallback_from, outcome);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one step `line` is, where it is one.
    fn cli(line: &str, output: &str) -> Option<Coordination> {
        let mut steps = super::cli(line, output);
        (steps.len() == 1).then(|| steps.remove(0))
    }

    /// Every step `line` is.
    fn steps(line: &str, output: &str) -> Vec<Coordination> {
        super::cli(line, output)
    }

    #[test]
    fn a_proposed_plan_reads_its_plan_title_and_answer() {
        let plan = |input: &str, output: &str| match claude("call", "ExitPlanMode", input, output)
            .map(|reading| (reading.is_card(), reading.involves_agents(), reading.kind))
        {
            Some((true, false, Kind::Plan(plan))) => plan,
            other => panic!("{other:?}"),
        };
        let input =
            serde_json::json!({"plan": "Some context\n\n## Retry failed uploads ##\n\n1. Retry"})
                .to_string();
        assert_eq!(
            plan(&input, "Approved · auto-accept edits"),
            Plan {
                text: "Some context\n\n## Retry failed uploads ##\n\n1. Retry".into(),
                title: "Retry failed uploads".into(),
                answer: Some(PlanAnswer::Approved(Some("auto-accept edits".into()))),
            }
        );
        assert_eq!(
            plan(&input, "Kept planning\n\nSmaller steps").answer,
            Some(PlanAnswer::KeptPlanning("Smaller steps".into()))
        );
        // Waiting, or with Claude's own result, it is unanswered; a `#tag`
        // is no heading.
        let waiting = plan("{}", "");
        assert_eq!(waiting, Plan::default());
        assert_eq!(plan(&input, "User has approved your plan.").answer, None);
        assert_eq!(plan(&input, "").untitled(), "Some context\n\n\n1. Retry");
        assert_eq!(
            plan(
                &serde_json::json!({"plan": "#tag\n# \nNo title"}).to_string(),
                ""
            )
            .title,
            ""
        );
        let item = Item {
            id: "call".into(),
            role: super::super::Role::Assistant,
            content: ItemContent::Tool {
                name: "ExitPlanMode".into(),
                input: "{}".into(),
                output: String::new(),
                status: ToolStatus::Running,
            },
            started_at: None,
            at: None,
        };
        assert!(may_recognize(&item, Provider::Claude));
        assert!(!may_recognize(&item, Provider::Codex));
    }

    #[test]
    fn json_cli_failures_cannot_hide_behind_a_successful_shell_pipeline() {
        let failure = serde_json::json!({"ok": false, "error": {"kind": "handle", "message": "No such recipient"}});
        let failed = cli(
            "cagents --json send peer hi 2>&1 | tail -1",
            &failure.to_string(),
        )
        .unwrap();
        assert_eq!(failed.status(ToolStatus::Succeeded), ToolStatus::Failed);
        assert_eq!(failed.outcome.error.as_deref(), Some("No such recipient"));
        let timeout = serde_json::json!({"ok": false, "error": {"kind": "timeout", "message": "Sent 45d4828a to session 95fcd1b9; it arrives as soon as that conversation is idle\nNo reply within 30 s."}});
        let sent = cli(
            "cagents --json ask peer hi 2>&1 | tail -1",
            &timeout.to_string(),
        )
        .unwrap();
        assert!(sent.outcome.receipt.is_some());
        // Waiting failed; delivery itself was confirmed, just as in human output.
        assert_eq!(sent.status(ToolStatus::Succeeded), ToolStatus::Succeeded);
        assert_eq!(sent.status(ToolStatus::Failed), ToolStatus::Failed);
    }

    #[test]
    fn a_message_that_went_was_sent_though_its_command_was_cut_short() {
        let sent =
            "Sent 45d4828a to session 95fcd1b9; it arrives as soon as that conversation is idle\n";
        let accepted = "Accepted agent 1a2b3c4d run 5e6f7a8b\n";
        for (line, output, went) in [
            ("cagents send 95fcd1b9 hi && sleep 300", sent, true),
            (
                "cagents agent send 1a2b3c4d Continue && sleep 300",
                accepted,
                true,
            ),
            ("cagents send 95fcd1b9 hi && sleep 300", "", false),
            // How a launch went is its agent's to say.
            ("cagents agent spawn Review && sleep 300", accepted, false),
        ] {
            let step = cli(line, output).unwrap();
            for ended in [ToolStatus::Failed, ToolStatus::Stopped] {
                let stands = if went { ToolStatus::Succeeded } else { ended };
                assert_eq!(step.status(ended), stands, "{line}: {output}");
            }
            assert_eq!(step.status(ToolStatus::Running), ToolStatus::Running);
        }
    }

    /// A prompt that waits prints how its run stood, and no receipt.
    #[test]
    fn a_prompt_that_waits_stands_as_its_run_does() {
        for (output, finished) in [
            ("Accepted agent 1a2b3c4d run 5e6f7a8b\n", false),
            (
                "agent 1a2b3c4d (codex) run 5e6f7a8b Running (wait timed out)\n",
                false,
            ),
            ("agent 1a2b3c4d (codex) run 5e6f7a8b Failed\n", false),
            (
                "agent 1a2b3c4d (codex) run 5e6f7a8b Succeeded\n\nDone\n",
                true,
            ),
        ] {
            let step = cli("cagents agent send 1a2b3c4d --wait Continue", output).unwrap();
            assert!(matches!(&step.kind, Kind::Message(message) if message.waits));
            assert!(step.outcome.run.is_some(), "{output}");
            for ended in [ToolStatus::Failed, ToolStatus::Stopped] {
                let stands = if finished {
                    ToolStatus::Succeeded
                } else {
                    ended
                };
                assert_eq!(step.status(ended), stands, "{output}");
            }
        }
    }

    #[test]
    fn a_sent_message_reads_its_recipient_body_and_receipt() {
        let sent = cli(
            r#"cagents send 95fcd1b9 "From the user: please stop sending" 2>&1 | tail -1"#,
            "Sent 45d4828a to session 95fcd1b9; it arrives as soon as that conversation is idle\n",
        )
        .expect("a send");
        assert!(sent.is_card());
        assert_eq!(sent.status(ToolStatus::Succeeded), ToolStatus::Succeeded);
        // `| tail -1` hides the exit status of a send the daemon refused.
        let refused = cli(
            "cagents send e493822d hi 2>&1 | tail -1",
            "cagents: InvalidRequest: That is you; a message must go to another session",
        )
        .unwrap();
        assert_eq!(refused.status(ToolStatus::Succeeded), ToolStatus::Failed);
        assert_eq!(
            refused.outcome.error.as_deref(),
            Some("InvalidRequest: That is you; a message must go to another session")
        );
        let Kind::Message(message) = &sent.kind else {
            panic!("a send is a message");
        };
        assert_eq!(
            (message.kind, message.to.as_str(), &message.body),
            (
                OutboundKind::Send,
                "95fcd1b9",
                &Text::Inline("From the user: please stop sending".into())
            )
        );
        let receipt = sent.outcome.receipt.expect("the CLI printed a receipt");
        assert_eq!(
            (receipt.message.as_str(), receipt.arrival),
            ("45d4828a", Arrival::WhenIdle)
        );
        // An ask confirms itself with its answer, and the CLI's notices
        // about its own diagnostics are no failure of the step.
        let notice = format!("cagents: {}", crate::diagnostics::FAILURE_NOTICE);
        let answered = cli(
            "cagents ask peer 'ok?' 2>&1",
            &format!("{notice}\nab12  from session 95fcd1b9\n  yes\n"),
        )
        .unwrap();
        assert_eq!(
            answered.status(ToolStatus::Succeeded),
            ToolStatus::Succeeded
        );
        let noted = cli("cagents send peer hi 2>&1 | tail -1", &notice).unwrap();
        assert_eq!(noted.outcome.error, None);
        // Only a message or a launch is read for a failure its exit status
        // hid: other commands print what they relay.
        let relayed = cli("cagents sessions | tail -5", "cagents: earlier failure\n").unwrap();
        assert_eq!(relayed.status(ToolStatus::Succeeded), ToolStatus::Succeeded);
    }

    #[test]
    fn a_message_piped_or_redirected_in_is_read_from_the_line() {
        let heredoc = cli("cagents ask parent - <<'EOF'\nShip it?\nEOF", "").unwrap();
        let echoed = cli("echo Ship it? | cagents send parent -", "").unwrap();
        for coordination in [heredoc, echoed] {
            let Kind::Message(message) = coordination.kind else {
                panic!("a message");
            };
            assert_eq!(message.body, Text::Inline("Ship it?\n".into()));
        }
        let wrapped = cli("timeout 60 env FOO=1 cagents inbox --wait", "").unwrap();
        assert_eq!(wrapped.kind, Kind::Act(Act::Inbox { waits: true }));
    }

    #[test]
    fn lines_that_are_not_one_cagents_invocation_are_left_alone() {
        assert!(cli("cargo test", "").is_none());
        assert!(cli("grep cagents src/main.rs", "").is_none());
        assert!(steps("echo $(cagents whoami)", "").is_empty());
        // It may not run.
        assert!(steps("true || cagents send x hi", "").is_empty());
        assert!(steps("cagents send a hi || cagents send b hi", "").is_empty());
        assert!(cli("cagents send x hi || echo failed", "").is_some());
        // A line that only contains an invocation is not that invocation.
        assert!(cli("git diff | cagents send reviewer -", "").is_none());
        // A checkout named for the program puts it in paths, not commands.
        assert!(!names_program(
            "cd ~/src/cagents/.worktrees/x && cargo test"
        ));
        assert!(names_program(
            "~/src/cagents/target/debug/cagents send x hi"
        ));
        assert!(names_program("echo hi|cagents"));
    }

    /// The line from the issue that labelled a look around the
    /// configuration directory "Listed live sessions", and the compound
    /// commands agents run alongside an invocation. A step is what the
    /// whole line is.
    #[test]
    fn a_compound_command_is_not_the_invocation_it_contains() {
        let output = r#"[{"id":"95fcd1b9","title":"Relocate the repo"}]"#;
        for line in [
            "ls ~/.config/cagents/ 2>/dev/null; find ~/.config/cagents -maxdepth 2 -name '*.toml' 2>/dev/null; timeout 20 cagents --device fw16 --no-start sessions --json 2>&1 | head -50",
            "cat ~/.config/cagents/devices.toml && cagents --device fw16 sessions",
            "cagents sessions --json | jq length; git status --short",
            "cargo build -q && cagents send parent 'build passed'",
            "gh pr view 3110 --json title | cagents send reviewer -",
            "/bin/bash -lc 'ls -la && cagents sessions'",
            // Beside other invocations, as beside one.
            "cagents send a hi && cargo test && cagents send b done",
            "cagents send a hi; ls; cagents send b hi",
            "for s in a b; do cagents send \"$s\" hi; git push; done",
            // A filter that also reads a file of its own.
            "cagents sessions | head -50 build.log",
            "cagents inbox | grep -n error notes.md",
            "cagents sessions | grep -eerror build.log",
            "cagents sessions | grep --regexp=error build.log",
            "cagents sessions --json | jq --slurpfile seen seen.json '.'",
            "cagents sessions --json | jq --rawfile notes notes.md '.'",
            // With no file, a recursive grep searches the working directory.
            "cagents sessions | grep -r Relocate",
            "cagents inbox | grep -rn error",
            "cagents sessions | grep --recursive Relocate",
            // What is piped into a command that does not read it.
            "cat review.md | cagents sessions",
            "echo hi | cagents send reviewer --file ./-",
        ] {
            assert!(steps(line, output).is_empty(), "{line}");
        }
    }

    /// The command from the issue: two peer messages in one step, each a
    /// heredoc, and each receipt on its own line.
    #[test]
    fn several_invocations_read_as_one_step_each_in_order() {
        let line = "cagents send bf9d5bc6 - <<'EOF'\nQuick peer heads-up (no reply needed):\n- uses `code` and **bold**\nEOF\ncagents send 85652355 - <<'EOF'\nQuick peer thought (no reply needed):\n- another\nEOF";
        let output = "Sent 24aaf6b8 to session bf9d5bc6 \"Fix the build\"; it arrives as soon as that conversation is idle\nSent 64044dc1 to session 85652355 \"Rank results\"; that conversation received it into the turn it is working on\n";
        let read = steps(line, output);
        let sent: Vec<(&str, &Text, &str, Arrival)> = read
            .iter()
            .map(|step| {
                let Kind::Message(message) = &step.kind else {
                    panic!("a message: {step:?}");
                };
                let receipt = step.outcome.receipt.as_ref().expect("its own receipt");
                (
                    message.to.as_str(),
                    &message.body,
                    receipt.message.as_str(),
                    receipt.arrival,
                )
            })
            .collect();
        assert_eq!(
            sent,
            [
                (
                    "bf9d5bc6",
                    &Text::Inline(
                        "Quick peer heads-up (no reply needed):\n- uses `code` and **bold**\n"
                            .into()
                    ),
                    "24aaf6b8",
                    Arrival::WhenIdle
                ),
                (
                    "85652355",
                    &Text::Inline("Quick peer thought (no reply needed):\n- another\n".into()),
                    "64044dc1",
                    Arrival::Steered
                ),
            ]
        );
        // Each reads its own line, and the first ended before the second.
        assert_eq!(
            read.iter()
                .map(|step| {
                    let sequenced = step.sequence.as_ref().unwrap();
                    (
                        output[sequenced.output.clone()].lines().count(),
                        sequenced.progress,
                    )
                })
                .collect::<Vec<_>>(),
            [(1, Progress::Passed), (1, Progress::Last)]
        );
        assert!(read.iter().all(|step| step.cli && step.is_card()));
        // A lone invocation keeps its whole output and no sequence.
        assert_eq!(cli("cagents send a hi", output).unwrap().sequence, None);
    }

    /// The shapes agents write several invocations in.
    #[test]
    fn several_invocations_are_read_through_their_separators_feeds_and_plumbing() {
        let recipients = |line: &str| {
            steps(line, "")
                .into_iter()
                .map(|step| match step.kind {
                    Kind::Message(message) => (message.to, message.body),
                    other => panic!("{line}: {other:?}"),
                })
                .collect::<Vec<_>>()
        };
        let hi = |to: &str| (to.to_owned(), Text::Inline("hi".into()));
        for line in [
            "cagents send a hi && cagents send b hi",
            "cagents send a hi; cagents send b hi",
            "cagents send a hi\ncagents send b hi",
            "cd /repo && cagents send a hi 2>&1 | tail -1 && sleep 1; cagents send b hi || echo failed",
            "cagents send a hi; echo ---; cagents send b hi",
            "bash -lc 'cagents send a hi && cagents send b hi'",
            "for to in a b; do cagents send \"$to\" hi; done",
            "for to in a b; do\n  cagents send \"${to}\" hi\ndone",
            "bash -lc 'for to in a b; do cagents send $to hi; done'",
        ] {
            assert_eq!(recipients(line), [hi("a"), hi("b")], "{line}");
        }
        let line = |to: &str, body: &str| (to.to_owned(), Text::Inline(body.into()));
        // Each fed its own message.
        assert_eq!(
            recipients(
                "echo 'First note' | cagents send a -\nprintf 'Second\\nnote\\n' | cagents send b -\ncagents send c - <<< 'Third'\ncat <<'EOF' | cagents send d -\nFourth\nEOF"
            ),
            [
                line("a", "First note\n"),
                line("b", "Second\nnote\n"),
                line("c", "Third\n"),
                line("d", "Fourth\n")
            ]
        );
        assert_eq!(
            recipients("cat review.md | cagents send a - && cagents send b - < notes.md"),
            [
                ("a".to_owned(), Text::File("review.md".into())),
                ("b".to_owned(), Text::File("notes.md".into()))
            ]
        );
        // A loop's passes share its heredoc, as written.
        assert_eq!(
            recipients(
                "for id in a b c; do\n  cagents send \"$id\" - <<'EOF'\nThe repo moved.\nEOF\ndone"
            ),
            ["a", "b", "c"].map(|to| line(to, "The repo moved.\n"))
        );
        // Launches and other commands read as what they did, in order.
        let kinds: Vec<Kind> = steps(
            "cagents agent spawn --name docs 'Write docs' && cagents agent spawn --name tests 'Write tests'; cagents whoami",
            "",
        )
        .into_iter()
        .map(|step| step.kind)
        .collect();
        assert!(
            matches!(
                kinds.as_slice(),
                [Kind::Spawn(docs), Kind::Spawn(tests), Kind::Act(Act::Whoami)]
                    if docs.agents[0].name == "docs" && tests.agents[0].name == "tests"
            ),
            "{kinds:?}"
        );
        assert_eq!(
            steps(
                "for host in fw16 local; do cagents --device \"$host\" sessions; done",
                ""
            )
            .len(),
            2
        );
        // Loops over what the line does not spell out, nested loops, and a
        // loop piped as a whole stay commands of their own.
        for line in [
            "for s in $SESSIONS; do cagents send \"$s\" hi; done",
            "for s in *.md; do cagents send x - < \"$s\"; done",
            "for s in \"$@\"; do cagents send \"$s\" hi; done",
            "for s in a b; do for t in c d; do cagents send \"$s$t\" hi; done; done",
            "for s in a b; do cagents send \"$s\" hi; done | tail -1",
            "for s in a b; do cagents send \"$s\" hi; done > sent.log",
            "while read s; do cagents send \"$s\" hi; done < sessions.txt",
            "if true; then cagents send a hi; fi",
            // One invocation's output piped into another's message.
            "cagents inbox | cagents send a -",
        ] {
            assert!(steps(line, "").is_empty(), "{line}");
        }
    }

    /// Each invocation reads its own lines of the output, so a refusal
    /// marks only the message it refused, and the receipt after it belongs
    /// to the next.
    /// The lines each invocation printed, as text.
    fn printed_by<'a>(read: &[Coordination], output: &'a str) -> Vec<&'a str> {
        read.iter()
            .map(|step| {
                &output[step
                    .sequence
                    .as_ref()
                    .expect("one of several")
                    .output
                    .clone()]
            })
            .collect()
    }

    const SENT_A: &str =
        "Sent 11111111 to session aaaaaaaa; it arrives as soon as that conversation is idle\n";
    const SENT_B: &str =
        "Sent 33333333 to session bbbbbbbb; it arrives as soon as that conversation is idle\n";

    /// A sent line can be followed by notes on how the message arrives; they
    /// stay with it, up to the next invocation's own first line.
    #[test]
    fn notes_after_a_receipt_stay_with_it() {
        let notes =
            "It runs as run 1a2b3c4d of agent 5e6f7a8b.\nBut that agent is at its usage limit.\n";
        let output = format!("{SENT_A}{notes}{SENT_B}");
        let read = steps("cagents send a hi; cagents send b hi", &output);
        assert_eq!(
            printed_by(&read, &output),
            [format!("{SENT_A}{notes}").as_str(), SENT_B]
        );
        // Where the next prints nothing to know it by, the line after the
        // receipt is its.
        let output = format!("{SENT_A}session aaaaaaaa \"Fix the build\"\n");
        let read = steps("cagents send a hi; cagents whoami", &output);
        assert_eq!(
            printed_by(&read, &output),
            [SENT_A, "session aaaaaaaa \"Fix the build\"\n"]
        );
    }

    /// An invocation whose output went elsewhere, or through a filter,
    /// takes no other invocation's receipt.
    #[test]
    fn hidden_or_trimmed_output_is_not_the_next_invocations() {
        let output = SENT_B;
        let read = steps("cagents send a hi >/dev/null; cagents send b hi", output);
        assert_eq!(printed_by(&read, output), ["", SENT_B]);
        assert!(read[1].outcome.receipt.is_some());
        // Its failure, which still prints, is its own.
        let refused = "cagents: no session a\n";
        let output = format!("{refused}{SENT_B}");
        let read = steps("cagents send a hi > /dev/null; cagents send b hi", &output);
        assert_eq!(printed_by(&read, &output), [refused, SENT_B]);
        assert_eq!(read[0].status(ToolStatus::Succeeded), ToolStatus::Failed);
        // What a filter left is the filtered invocation's.
        let output = format!("24aaf6b8\n{SENT_B}");
        let read = steps(
            "cagents send a hi --json | jq -r .data.message.id; cagents send b hi",
            &output,
        );
        assert_eq!(printed_by(&read, &output), ["24aaf6b8\n", SENT_B]);
        let output = format!("{SENT_A}{SENT_B}");
        let read = steps("cagents send a hi | tail -1; cagents send b hi", &output);
        assert_eq!(printed_by(&read, &output), [SENT_A, SENT_B]);
        assert_eq!(
            read.iter()
                .map(|step| step
                    .outcome
                    .receipt
                    .as_ref()
                    .map(|receipt| receipt.message.as_str()))
                .collect::<Vec<_>>(),
            [Some("11111111"), Some("33333333")]
        );
    }

    /// An ask whose wait timed out was sent but is not answered, though the
    /// command went on.
    #[test]
    fn an_ask_that_timed_out_among_several_failed() {
        let output = format!(
            "cagents: Sent 11111111 to session aaaaaaaa; it arrives as soon as that conversation is idle\nNo reply within 90 s; a later reply arrives as a message.\n{SENT_B}"
        );
        let read = steps("cagents ask a 'ready?'; cagents send b hi", &output);
        assert!(read[0].outcome.receipt.is_some());
        assert!(read[0].outcome.messages.is_empty());
        assert_eq!(
            read.iter()
                .map(|step| step.status(ToolStatus::Succeeded))
                .collect::<Vec<_>>(),
            [ToolStatus::Failed, ToolStatus::Succeeded]
        );
    }

    /// #8220: an ask that woke a cold recipient prints a "Session ..."
    /// notice followed by a blank line before its reply; after a send,
    /// `sent_note` must not absorb that wake-up notice into the send.
    #[test]
    fn ask_cold_wake_notice_after_send_belongs_to_the_ask() {
        let cold_ask = "Session bbbbbbbb had been inactive for 14 hours, so waking it rereads 1.2M tokens.\n\nab12  from session bbbbbbbb\n  Ready.\n";
        let output = format!("{SENT_A}{cold_ask}");
        let read = steps("cagents send a hi; cagents ask b 'ready?'", &output);
        assert_eq!(printed_by(&read, &output), [SENT_A, cold_ask]);
        assert!(read[0].outcome.receipt.is_some());
        assert_eq!(read[1].outcome.messages.len(), 1);

        // When both the send and the ask wake cold recipients, only the
        // send's own line (without a trailing blank line) stays with the send.
        let cold_send =
            "Session aaaaaaaa had been inactive for 2 hours, so waking it rereads 200k tokens.\n";
        let both = format!("{SENT_A}{cold_send}{cold_ask}");
        let read = steps("cagents send a hi; cagents ask b 'ready?'", &both);
        assert_eq!(
            printed_by(&read, &both),
            [format!("{SENT_A}{cold_send}"), cold_ask.to_owned()]
        );
        assert!(read[0].outcome.receipt.is_some());
        assert_eq!(read[1].outcome.messages.len(), 1);
    }

    /// #8220: consecutive `ask` invocations split cleanly even when the first
    /// received multiple replies (joined by blank lines) or either woke a cold
    /// session (`Session ...\n\n<reply>`).
    #[test]
    fn consecutive_asks_split_with_multiple_replies_cold_wakes_and_errors() {
        // 1. Single reply each.
        let reply_a = "ab12  from session aaaaaaaa\n  First answer.\n";
        let reply_b = "cd34  from session bbbbbbbb\n  Second answer.\n";
        let output = format!("{reply_a}{reply_b}");
        let read = steps("cagents ask a 'q1'; cagents ask b 'q2'", &output);
        assert_eq!(printed_by(&read, &output), [reply_a, reply_b]);
        assert_eq!(read[0].outcome.messages.len(), 1);
        assert_eq!(read[1].outcome.messages.len(), 1);

        // 2. First ask received two replies separated by a blank line; both stay on A.
        let multi_a = "ab12  from session aaaaaaaa\n  Part one.\n\nef56  from session aaaaaaaa\n  Part two.\n";
        let output = format!("{multi_a}{reply_b}");
        let read = steps("cagents ask a 'q1'; cagents ask b 'q2'", &output);
        assert_eq!(printed_by(&read, &output), [multi_a, reply_b]);
        assert_eq!(read[0].outcome.messages.len(), 2);
        assert_eq!(read[1].outcome.messages.len(), 1);

        // 3. Both asks print cold-wake notices followed by blank lines before replies.
        let cold_a = "Session aaaaaaaa had been inactive for 2 hours, so waking it rereads 200k tokens.\n\nab12  from session aaaaaaaa\n  Ready A.\n";
        let cold_b = "Session bbbbbbbb had been inactive for 2 hours, so waking it rereads 200k tokens.\n\ncd34  from session bbbbbbbb\n  Ready B.\n";
        let output = format!("{cold_a}{cold_b}");
        let read = steps("cagents ask a 'q1'; cagents ask b 'q2'", &output);
        assert_eq!(printed_by(&read, &output), [cold_a, cold_b]);
        assert_eq!(read[0].outcome.messages.len(), 1);
        assert_eq!(read[1].outcome.messages.len(), 1);

        // 4. First ask gets two replies, second prints nothing or prints a CLI error.
        let read = steps("cagents ask a 'q1'; cagents ask b 'q2'", multi_a);
        assert_eq!(printed_by(&read, multi_a), [multi_a, ""]);
        assert_eq!(read[0].outcome.messages.len(), 2);
        assert!(read[1].outcome.messages.is_empty());

        let err_b = "cagents: no session named b\n";
        let output = format!("{multi_a}{err_b}");
        let read = steps("cagents ask a 'q1'; cagents ask b 'q2'", &output);
        assert_eq!(printed_by(&read, &output), [multi_a, err_b]);
        assert_eq!(read[0].outcome.messages.len(), 2);
        assert_eq!(read[1].outcome.error.as_deref(), Some("no session named b"));

        // 5. First ask fails, second ask succeeds.
        let err_a = "cagents: no session named a\n";
        let output = format!("{err_a}{reply_b}");
        let read = steps("cagents ask a 'q1'; cagents ask b 'q2'", &output);
        assert_eq!(printed_by(&read, &output), [err_a, reply_b]);
        assert_eq!(read[0].outcome.error.as_deref(), Some("no session named a"));
        assert_eq!(read[1].outcome.messages.len(), 1);

        // 6. Multi-paragraph reply body (blank line indented with two spaces) stays on A.
        let multipara_a = "ab12  from session aaaaaaaa\n  Para one.\n  \n  Para two.\n";
        let output = format!("{multipara_a}{reply_b}");
        let read = steps("cagents ask a 'q1'; cagents ask b 'q2'", &output);
        assert_eq!(printed_by(&read, &output), [multipara_a, reply_b]);
        assert_eq!(read[0].outcome.messages.len(), 1);
        assert_eq!(read[1].outcome.messages.len(), 1);

        // 7. Empty-body reply on A (`heading\n\n`) splits cleanly before B,
        //    whereas two replies inside A after an empty body (`heading\n\n\nheading`) stay on A.
        let empty_a = "ab12  from session aaaaaaaa\n\n";
        let output = format!("{empty_a}{reply_b}");
        let read = steps("cagents ask a 'q1'; cagents ask b 'q2'", &output);
        assert_eq!(printed_by(&read, &output), [empty_a, reply_b]);
        assert_eq!(read[0].outcome.messages.len(), 1);
        assert_eq!(read[1].outcome.messages.len(), 1);

        let empty_then_second_a =
            "ab12  from session aaaaaaaa\n\n\nef56  from session aaaaaaaa\n  Follow-up.\n";
        let output = format!("{empty_then_second_a}{reply_b}");
        let read = steps("cagents ask a 'q1'; cagents ask b 'q2'", &output);
        assert_eq!(printed_by(&read, &output), [empty_then_second_a, reply_b]);
        assert_eq!(read[0].outcome.messages.len(), 2);
        assert_eq!(read[1].outcome.messages.len(), 1);

        // 8. Hidden predecessor (`>/dev/null`) does not swallow the following ask's reply.
        let read = steps("cagents ask a 'q1' >/dev/null; cagents ask b 'q2'", reply_b);
        assert_eq!(printed_by(&read, reply_b), ["", reply_b]);
        assert!(read[0].outcome.messages.is_empty());
        assert_eq!(read[1].outcome.messages.len(), 1);

        // 9. Cold-wake notice on B still splits even after an empty-body reply on A.
        let output = format!("{empty_a}{cold_b}");
        let read = steps("cagents ask a 'q1'; cagents ask b 'q2'", &output);
        assert_eq!(printed_by(&read, &output), [empty_a, cold_b]);
        assert_eq!(read[0].outcome.messages.len(), 1);
        assert_eq!(read[1].outcome.messages.len(), 1);
    }

    /// An invocation that prints nothing to know it by keeps its first
    /// line, though the next would take it: a failure, or its JSON.
    #[test]
    fn an_unheaded_invocation_keeps_its_first_line() {
        let refused = "cagents: not inside a cagents session\n";
        let output = format!("{refused}{SENT_B}");
        let read = steps("cagents inbox; cagents send b hi", &output);
        assert_eq!(printed_by(&read, &output), [refused, SENT_B]);
        assert!(read[1].outcome.error.is_none());
        let inbox = "{\"ok\":true,\"command\":\"inbox\",\"data\":{\"messages\":[]}}\n";
        let sent = "{\"ok\":false,\"error\":{\"message\":\"no session b\"}}\n";
        let output = format!("{inbox}{sent}");
        let read = steps("cagents inbox --json; cagents send b hi --json", &output);
        assert_eq!(printed_by(&read, &output), [inbox, sent]);
    }

    /// #8210: the exit status Claude Code heads a failed command's output
    /// with is no invocation's: the first message keeps its receipt, the
    /// ask its answer, and only the one refused failed.
    #[test]
    fn a_failed_commands_exit_status_line_is_no_invocations() {
        let output = "Exit code 1\n\
            Sent 24aaf6b8 to session 5b1e0c2a \"docs-review\"; it arrives as soon as that conversation is idle\n\
            ab12  from session 7c3d9e41\n  Yes.\n\
            cagents: no session named triage";
        let read = steps(
            "cagents send docs-review hi\ncagents ask perf-audit 'ready?'\ncagents send triage 'close it'",
            output,
        );
        assert_eq!(read.len(), 3);
        assert!(read[0].outcome.receipt.is_some());
        assert!(read[0].outcome.error.is_none());
        assert!(read[1].outcome.receipt.is_none());
        assert_eq!(read[1].outcome.messages.len(), 1);
        assert!(read[2].outcome.error.is_some());
        assert!(!printed_by(&read, output).concat().contains("Exit code"));
        assert_eq!(
            read.iter()
                .map(|step| step.status(ToolStatus::Failed))
                .collect::<Vec<_>>(),
            [
                ToolStatus::Succeeded,
                ToolStatus::Succeeded,
                ToolStatus::Failed
            ]
        );
        // An inbox's messages stay its own, though an ask follows it.
        let listed =
            "ab12  from session 7c3d9e41\n  First.\ncd34  from session 95fcd1b9\n  Second.\n";
        let read = steps("cagents inbox; cagents ask perf-audit 'ready?'", listed);
        assert_eq!(printed_by(&read, listed), [listed, ""]);
        assert!(read[1].outcome.messages.is_empty());
    }

    /// What the shell printed in place of an invocation that never ran, as
    /// for a feed it could not open or a program it could not find, is that
    /// invocation's: the next one's receipt stays with the next one, and
    /// the one that never ran reads as failed rather than sent.
    #[test]
    fn a_shell_failure_is_its_invocations_own() {
        for refusal in [
            "bash: line 1: missing.md: No such file or directory\n",
            "bash: cagents: command not found\n",
        ] {
            let output = format!("{refusal}{SENT_B}");
            let read = steps("cagents send a - < missing.md; cagents send b hi", &output);
            assert_eq!(printed_by(&read, &output), [refusal, SENT_B], "{refusal}");
            assert_eq!(read[0].outcome.error.as_deref(), Some(refusal.trim_end()));
            assert!(read[0].outcome.receipt.is_none());
            assert_eq!(read[0].status(ToolStatus::Succeeded), ToolStatus::Failed);
            assert!(read[1].outcome.receipt.is_some());
            assert_eq!(read[1].status(ToolStatus::Succeeded), ToolStatus::Succeeded);
        }
    }

    /// A send's notes on how its message arrives stay with it even where
    /// the next invocation prints nothing to know it by; only a line no
    /// send prints is the next one's.
    #[test]
    fn a_sends_notes_are_not_the_next_invocations() {
        let notes =
            "It runs as run 1a2b3c4d of agent 5e6f7a8b.\nBut that agent is at its usage limit.\n";
        let listed = "session aaaaaaaa \"Fix the build\"\n";
        let output = format!("{SENT_A}{notes}{listed}");
        let read = steps("cagents send a hi; cagents whoami", &output);
        assert_eq!(
            printed_by(&read, &output),
            [format!("{SENT_A}{notes}").as_str(), listed]
        );
    }

    /// An invocation whose output went elsewhere is marked so, as printing
    /// nothing then confirms nothing.
    #[test]
    fn hidden_output_is_marked() {
        let read = steps(
            "cagents send a hi >/dev/null 2>&1; cagents send b hi",
            SENT_B,
        );
        let hidden: Vec<bool> = read
            .iter()
            .map(|step| step.sequence.as_ref().unwrap().hidden)
            .collect();
        assert_eq!(hidden, [true, false]);
    }

    /// What sets up or reports around invocations does nothing else: no
    /// file written but one an invocation reads, no command run unseen, and
    /// nothing in the background beside them.
    #[test]
    fn incidental_commands_hide_no_work() {
        for line in [
            "echo x >> ~/.bashrc; cagents send a hi",
            "echo \"$(git push -f)\"; cagents send a hi",
            "echo `git push`; cagents send a hi; cagents send b hi",
            "echo \"$(git push)\" | cagents send a -",
            "printf 'hi\\n' > /tmp/m.md && cagents send a - < /tmp/other.md",
            "cagents send a hi & cagents send b hi",
            "cagents send a hi | tr a-z A-Z > /tmp/out; cd \"$(mktemp -d)\"",
        ] {
            assert!(steps(line, "").is_empty(), "{line}");
        }
        let written = steps(
            "printf 'hi\\n' > /tmp/m.md && cagents send a - < /tmp/m.md",
            "",
        );
        assert!(
            matches!(&written[..], [Coordination { kind: Kind::Message(message), .. }] if message.body == Text::File("/tmp/m.md".into())),
            "{written:?}"
        );
        assert_eq!(
            steps("echo sending; cagents send a hi; echo done", "").len(),
            1
        );
    }

    #[test]
    fn each_invocation_reads_its_own_output() {
        let line = "cagents send a hi; cagents send me hi; cagents send b hi";
        let output = "Sent 11111111 to session aaaaaaaa; it arrives as soon as that conversation is idle\ncagents: InvalidRequest: That is you; a message must go to another session\nSent 33333333 to session bbbbbbbb; it arrives as soon as that conversation is idle\n";
        let read = steps(line, output);
        let receipts: Vec<Option<&str>> = read
            .iter()
            .map(|step| {
                step.outcome
                    .receipt
                    .as_ref()
                    .map(|receipt| receipt.message.as_str())
            })
            .collect();
        assert_eq!(receipts, [Some("11111111"), None, Some("33333333")]);
        assert_eq!(
            read[1].outcome.error.as_deref(),
            Some("InvalidRequest: That is you; a message must go to another session")
        );
        assert!(read[0].outcome.error.is_none() && read[2].outcome.error.is_none());
        let statuses = |reported| {
            read.iter()
                .map(|step| step.status(reported))
                .collect::<Vec<_>>()
        };
        // The command's success does not hide the refusal, nor its failure
        // the messages that went.
        assert_eq!(
            statuses(ToolStatus::Succeeded),
            [
                ToolStatus::Succeeded,
                ToolStatus::Failed,
                ToolStatus::Succeeded
            ]
        );
        assert_eq!(
            statuses(ToolStatus::Failed),
            [
                ToolStatus::Succeeded,
                ToolStatus::Failed,
                ToolStatus::Succeeded
            ]
        );

        // `&&` stops at a failure: what never ran is not sent.
        let stopped = steps(
            "cagents send me hi && cagents send b hi",
            "cagents: InvalidRequest: That is you; a message must go to another session\n",
        );
        assert_eq!(
            stopped
                .iter()
                .map(|step| (
                    step.sequence.as_ref().unwrap().progress,
                    step.status(ToolStatus::Failed)
                ))
                .collect::<Vec<_>>(),
            [
                (Progress::Last, ToolStatus::Failed),
                (Progress::Ahead, ToolStatus::Failed)
            ]
        );

        // Still running: the first has gone, the second is under way.
        let running = steps(
            "cagents send a hi && cagents ask b 'ok?'",
            "Sent 11111111 to session aaaaaaaa; it arrives as soon as that conversation is idle\n",
        );
        assert_eq!(
            running
                .iter()
                .map(|step| step.status(ToolStatus::Running))
                .collect::<Vec<_>>(),
            [ToolStatus::Succeeded, ToolStatus::Running]
        );

        // The inbox after a message reads its own messages, and a launch
        // after it its own run.
        let bodies = |step: &Coordination| {
            step.outcome
                .messages
                .iter()
                .map(|message| message.body.clone())
                .collect::<Vec<_>>()
        };
        let output = "Sent 11111111 to session aaaaaaaa; it arrives as soon as that conversation is idle\ncd34  from session cccccccc\n  unrelated\nAccepted agent 5a5a5a5a run 6b6b6b6b\n";
        let read = steps(
            "cagents send a hi && cagents inbox && cagents agent spawn 'Write docs'",
            output,
        );
        assert!(bodies(&read[0]).is_empty());
        assert_eq!(bodies(&read[1]), ["unrelated"]);
        assert_eq!(
            read[2].outcome.run.as_ref().map(|run| run.agent.as_str()),
            Some("5a5a5a5a")
        );
        // An ask's answers and an inbox's messages read alike, so the
        // inbox's go with the ask; the launch still has its run.
        let output = "Sent 11111111 to session aaaaaaaa; it arrives as soon as that conversation is idle\nab12  from session aaaaaaaa\n  yes\nAccepted agent 5a5a5a5a run 6b6b6b6b\n";
        let read = steps(
            "cagents ask a 'ok?' && cagents inbox && cagents agent spawn 'Write docs'",
            output,
        );
        assert_eq!(bodies(&read[0]), ["yes"]);
        assert!(read[0].outcome.run.is_none());
        assert_eq!(
            read[2].outcome.run.as_ref().map(|run| run.agent.as_str()),
            Some("5a5a5a5a")
        );
        assert_eq!(
            read.iter()
                .map(|step| step.sequence.as_ref().unwrap().progress)
                .collect::<Vec<_>>(),
            [Progress::Passed, Progress::Passed, Progress::Last]
        );
        // A message after one that printed nothing to tell it by still
        // reads its own receipt.
        let read = steps(
            "cagents send a hi; cagents whoami; cagents send b hi",
            "Sent 11111111 to session aaaaaaaa; it arrives as soon as that conversation is idle\nSent 22222222 to session bbbbbbbb; it arrives as soon as that conversation is idle\n",
        );
        assert_eq!(
            read[2]
                .outcome
                .receipt
                .as_ref()
                .map(|receipt| receipt.message.as_str()),
            Some("22222222")
        );

        // Replies in JSON are one line each.
        let json = |id: &str| {
            serde_json::json!({"ok": false, "error": {"kind": "handle", "message": format!("No such recipient {id}")}})
                .to_string()
        };
        let read = steps(
            "cagents --json send a hi; cagents --json send b hi",
            &format!("{}\n{}\n", json("a"), json("b")),
        );
        assert_eq!(
            read.iter()
                .map(|step| step.outcome.error.clone())
                .collect::<Vec<_>>(),
            [
                Some("No such recipient a".to_owned()),
                Some("No such recipient b".to_owned())
            ]
        );

        // The CLI's notices about its own diagnostics belong to no one.
        let notice = format!("cagents: {}", crate::diagnostics::FAILURE_NOTICE);
        let read = steps(
            "cagents send a hi; cagents send b hi",
            &format!(
                "{notice}\nSent 11111111 to session aaaaaaaa; it arrives as soon as that conversation is idle\nSent 22222222 to session bbbbbbbb; it arrives as soon as that conversation is idle\n"
            ),
        );
        assert!(
            read.iter()
                .all(|step| step.outcome.receipt.is_some() && step.outcome.error.is_none())
        );
    }

    #[test]
    fn a_send_keeps_the_note_that_it_reopened_a_chat() {
        let sent = format!(
            "Sent 11111111 to session aaaaaaaa; that agent started a run with it now\n{}\nIt runs as run 5e6f7a8b\n",
            crate::control::transcript_output::CHAT_REOPENED
        );
        let read = steps(
            "cagents send a hi; cagents inbox",
            &format!("{sent}No messages\n"),
        );
        assert_eq!(
            read[1].sequence.as_ref().unwrap().output.start,
            sent.len(),
            "the note is the send's"
        );
    }

    /// One that waits for an agent slot prints the acceptance at once and how
    /// its run went last; the second is not the next invocation's.
    #[test]
    fn a_waited_run_keeps_both_lines_it_prints() {
        let runs = |line: &str, output: &str| {
            steps(line, output)
                .into_iter()
                .map(|step| step.outcome.run.map(|run| (run.agent, run.result)))
                .collect::<Vec<_>>()
        };
        let run = |agent: &str, result: &str| Some((agent.to_owned(), result.to_owned()));
        let accepted = "Accepted agent 1a2b3c4d run 5e6f7a8b; no agent slot is free\n";
        let went = "agent 1a2b3c4d (codex) run 5e6f7a8b Succeeded\n\nDone.\n";
        let other = "agent 9c8d7e6f (codex) run 11112222 Succeeded\n\nOther.\n";
        assert_eq!(
            runs(
                "cagents agent send 1a2b3c4d --wait go; cagents agent status 9c8d7e6f",
                &format!("{accepted}{went}{other}"),
            ),
            [run("1a2b3c4d", "Done."), run("9c8d7e6f", "Other.")]
        );
        // Without a wait, how it went is what the next one says of it.
        assert_eq!(
            runs(
                "cagents agent send 1a2b3c4d go; cagents agent status 1a2b3c4d",
                &format!("{accepted}{went}"),
            ),
            [run("1a2b3c4d", ""), run("1a2b3c4d", "Done.")]
        );
    }

    #[test]
    fn echo_and_printf_bodies_read_as_the_shell_writes_them() {
        let body = |line: &str| match cli(line, "").map(|step| step.kind) {
            Some(Kind::Message(message)) => message.body,
            other => panic!("{line}: {other:?}"),
        };
        for (line, text) in [
            ("echo -n 'No newline' | cagents send a -", "No newline"),
            ("echo -e 'Two\\nlines' | cagents send a -", "Two\nlines\n"),
            ("echo -x hi | cagents send a -", "-x hi\n"),
            ("printf 'Done: 100%%\\n' | cagents send a -", "Done: 100%\n"),
            ("printf '%s\\n' one two | cagents send a -", "one\ntwo\n"),
        ] {
            assert_eq!(body(line), Text::Inline(text.into()), "{line}");
        }
        // A format that converts words it does not take, the line does not
        // hold.
        assert!(steps("printf '%d items' | cagents send a -", "").is_empty());
    }

    /// What may surround an invocation without changing what the line is:
    /// where and when it runs, the message it is fed, how its output is
    /// trimmed, and how its failure is reported.
    #[test]
    fn an_invocation_keeps_its_meaning_through_setup_and_plumbing() {
        let sessions = Kind::Act(Act::Sessions);
        for line in [
            "timeout 20 cagents --device fw16 --no-start sessions --json",
            "cd /repo && timeout 20 cagents --device fw16 --no-start sessions --json 2>&1 | head -50",
            "set -euo pipefail; cagents sessions | jq -r '.[].id' | sort",
            "sleep 30; cagents sessions 2>/dev/null || echo 'daemon unreachable'",
            "cd /repo || exit 1; export CAGENTS_DEVICE=fw16; cagents sessions",
            "bash -lc 'cagents sessions | tail -5'",
            "cagents --json sessions | jq -r --arg d fw16 '.[] | select(.device == $d) | .id' | head -n 3",
            "cagents sessions 2>&1 | grep -E 'Relocate|Review' | cut -d ' ' -f 1",
            "cagents sessions | head --lines 5",
            "cagents sessions | grep -A3 -e Relocate -e Review",
            "cagents sessions | sort -k 2 | uniq -c",
            "cagents sessions | nl -w 3 -s ': '",
            "cagents sessions | column -t -N ID,TITLE -R ID",
            "cagents --json sessions | jq -L lib -r '.[].id'",
            "cagents sessions | rg -g '*.rs' -t rust -M 80 Relocate",
            "cagents sessions | rg -r X Relocate",
        ] {
            assert_eq!(
                cli(line, "").map(|step| step.kind),
                Some(sessions.clone()),
                "{line}"
            );
        }
        let fed = cli("cat <<'EOF' | cagents send parent -\nDone.\nEOF\n", "").unwrap();
        let Kind::Message(message) = fed.kind else {
            panic!("a message");
        };
        assert_eq!(message.body, Text::Inline("Done.\n".into()));
        // `cat` of a file into it is the file, as `<` gives it.
        let fed = cli("cat review.md | cagents send reviewer -", "").unwrap();
        let Kind::Message(message) = fed.kind else {
            panic!("a message");
        };
        assert_eq!(message.body, Text::File("review.md".into()));
        // A ticket body or a definition read from `-` takes what is piped.
        let commented = cli(
            "cat <<'EOF' | cagents linear comment add --current --body-file -\nLooks right.\nEOF\n",
            "",
        )
        .unwrap();
        assert!(
            matches!(
                commented.kind,
                Kind::Act(Act::Linear {
                    verb: "Commented on",
                    ..
                })
            ),
            "{:?}",
            commented.kind
        );
        assert!(
            cli(
                "cat automation.json | cagents automation create --definition -",
                ""
            )
            .is_some()
        );
    }

    /// The step that started an Antigravity subagent links to it, and the
    /// subagent's own state, not the call's, says how it stands.
    #[test]
    fn an_antigravity_subagent_is_started_by_its_invoke_call() {
        let input = r#"{"Model":"inherit","Prompt":"Run make check","Role":"Release Checker","TypeName":"self"}"#;
        let started = native(
            Provider::Antigravity,
            "tool:call_1",
            ANTIGRAVITY_SUBAGENT,
            input,
            "",
        )
        .unwrap();
        // The same call as a frame without the tool's name shows it.
        let titled = "Run invoke_subagent";
        assert_eq!(
            native(Provider::Antigravity, "tool:call_1", titled, input, ""),
            Some(started.clone())
        );
        assert_eq!(started.subagents, ["tool:call_1"]);
        let Kind::Spawn(spawn) = &started.kind else {
            panic!("an invoke call is a spawn");
        };
        assert!(!spawn.waits);
        assert_eq!(spawn.model, "");
        assert_eq!(
            (spawn.agents[0].kind.as_str(), &spawn.agents[0].prompt),
            ("Release Checker", &Text::Inline("Run make check".into()))
        );
        // Another provider's tool of that title is not one, nor is another
        // of Antigravity's tools.
        assert!(
            native(
                Provider::Muse,
                "tool:call_1",
                ANTIGRAVITY_SUBAGENT,
                input,
                ""
            )
            .is_none()
        );
        assert!(
            native(
                Provider::Antigravity,
                "tool:call_2",
                "Run list_dir",
                "{}",
                ""
            )
            .is_none()
        );
    }

    #[test]
    fn antigravity_messages_and_managed_agents_are_read() {
        fn read(name: &str, input: &str) -> Option<Coordination> {
            native(Provider::Antigravity, "tool:m", name, input, "")
        }
        for (to, subagents) in [
            ("tool:call_1", vec!["tool:call_1"]),
            (
                "9f0c1a52-6d0e-4b86-9a53-0f4d5a1c2b3e",
                vec!["9f0c1a52-6d0e-4b86-9a53-0f4d5a1c2b3e"],
            ),
            ("the main conversation", vec![]),
        ] {
            let input =
                serde_json::json!({"Recipient": to, "Message": "How far are you?"}).to_string();
            let sent = read(ANTIGRAVITY_MESSAGE, &input).unwrap();
            assert_eq!(sent.subagents, subagents);
            let Kind::Message(message) = &sent.kind else {
                panic!("a message");
            };
            assert_eq!(message.to, to);
            assert_eq!(message.body, Text::Inline("How far are you?".into()));
        }
        let stopped = read(
            ANTIGRAVITY_MANAGE,
            r#"{"Action":"kill","ConversationIds":["tool:call_1"]}"#,
        )
        .unwrap();
        assert_eq!(
            stopped.kind,
            Kind::Act(Act::Close {
                agents: vec!["tool:call_1".into()]
            })
        );
        assert!(stopped.output_is_agent_states());
        let listed = read(ANTIGRAVITY_MANAGE, r#"{"Action":"list"}"#).unwrap();
        assert_eq!(listed.kind, Kind::Act(Act::Agents));
        // An action a later version adds keeps its plain row.
        assert!(read(ANTIGRAVITY_MANAGE, r#"{"Action":"pause"}"#).is_none());
    }

    #[test]
    fn claude_agents_and_messages_read_their_input() {
        let input =
            r#"{"description":"Review the PR","prompt":"Look at #12","subagent_type":"Explore"}"#;
        let started = native(Provider::Claude, "toolu_1", "Agent", input, "Looks good.").unwrap();
        assert_eq!(started.subagents, ["toolu_1"]);
        let Kind::Spawn(spawn) = &started.kind else {
            panic!("an agent call is a spawn");
        };
        assert!(spawn.waits);
        assert_eq!(
            (spawn.agents[0].kind.as_str(), &spawn.agents[0].prompt),
            ("Explore", &Text::Inline("Look at #12".into()))
        );
        assert_eq!(started.outcome.run.unwrap().result, "Looks good.");
        // Claude Code's usage trailer is not the report, and a report
        // handed back as a message is shown where it arrives.
        let trailed = "Looks good.\nagentId: a1 (use SendMessage with to: 'a1')\n<usage>total_tokens: 9</usage>";
        assert_eq!(claude_report(trailed).as_deref(), Some("Looks good."));
        let handed =
            "This agent's report was delivered to you as a message from \"a1\".\n\nagentId: a1";
        assert_eq!(claude_report(handed), None);

        let background = r#"{"prompt":"x","run_in_background":true}"#;
        let launched =
            native(Provider::Claude, "toolu_2", "Agent", background, "Launched").unwrap();
        assert!(launched.outcome.run.is_none());
        // Claude Code may background an agent it was not asked to; its
        // acknowledgement is not a report either.
        let acknowledged = "Async agent launched successfully. (This tool result is internal metadata.)\nagentId: a2 (internal ID)\nThe agent is working in the background.";
        let unasked = native(Provider::Claude, "toolu_5", "Agent", input, acknowledged).unwrap();
        assert!(unasked.outcome.run.is_none());
        assert!(matches!(
            unasked.kind,
            Kind::Spawn(Spawn { waits: false, .. })
        ));

        let sent = native(
            Provider::Claude,
            "toolu_3",
            "SendMessage",
            r#"{"to":"reviewer","message":"Also check docs","summary":"docs"}"#,
            "",
        )
        .unwrap();
        let Kind::Message(message) = sent.kind else {
            panic!("a message");
        };
        assert_eq!(
            (message.to.as_str(), message.summary.as_str()),
            ("reviewer", "docs")
        );
        assert!(!sent.cli, "a provider's own tool addresses its agents");
        assert!(native(Provider::Claude, "toolu_4", "Bash", "{}", "").is_none());
    }

    /// Claude's `SendMessage` names its recipient by agent ID or by name, and
    /// answers with JSON saying whether it went and which agent it reached.
    #[test]
    fn claude_messages_read_whom_they_reached_and_how_it_went() {
        let send = |to: &str, output: &str| {
            native(
                Provider::Claude,
                "toolu_send",
                "SendMessage",
                &serde_json::json!({"to": to, "message": "The repo moved", "summary": "repo moved"})
                    .to_string(),
                output,
            )
            .unwrap()
        };
        let queued = send(
            "a1892b93e88999a7d",
            r#"{"success":true,"message":"Message queued for delivery to a1892b93e88999a7d at its next tool round.","pin":{"id":"a1892b93e88999a7d","name":"a1892b93e88999a7d","ref":"68cf75"}}"#,
        );
        assert_eq!(queued.subagents, ["a1892b93e88999a7d"]);
        assert_eq!(queued.outcome.delivery, Some(Delivery::Queued));
        assert_eq!(queued.status(ToolStatus::Succeeded), ToolStatus::Succeeded);
        // A name resolves to the agent ID the result pinned.
        let named = send(
            "reviewer",
            r#"{"success":true,"message":"Resuming agent reviewer","revivedAgentId":"a0aac0bb27f14ac7e","pin":{"id":"a0aac0bb27f14ac7e","name":"reviewer","ref":"04aad4"}}"#,
        );
        assert_eq!(named.subagents, ["a0aac0bb27f14ac7e"]);
        assert_eq!(named.outcome.delivery, Some(Delivery::Resumed));
        // Claude reports a refusal as a successful call.
        let refused = send(
            "persist-ui-state",
            r#"{"success":false,"message":"No agent named 'persist-ui-state' is reachable.\nUse ListAgents to see everyone you can message."}"#,
        );
        assert_eq!(refused.status(ToolStatus::Succeeded), ToolStatus::Failed);
        assert_eq!(
            refused.outcome.error.as_deref(),
            Some("No agent named 'persist-ui-state' is reachable.")
        );
        assert_eq!(refused.subagents, ["persist-ui-state"]);
        // Until the result arrives, the recipient is as the call named it.
        assert_eq!(
            send("a1892b93e88999a7d", "").subagents,
            ["a1892b93e88999a7d"]
        );
        assert_eq!(send("a1892b93e88999a7d", "").outcome, Outcome::default());
        let inbox = send(
            "uds:/run/user/1000/cc-socks/1.sock",
            r#"{"success":true,"message":"Sent; in that session's inbox, not yet read by its Claude"}"#,
        );
        assert!(
            inbox.subagents.is_empty(),
            "another session is not an agent of this one"
        );
        assert_eq!(inbox.outcome.delivery, Some(Delivery::Inbox));
        assert!(send("*", "").subagents.is_empty());
        // A background agent's task is its agent ID.
        let stopped = native(
            Provider::Claude,
            "toolu_stop",
            "TaskStop",
            r#"{"task_id":"a1892b93e88999a7d"}"#,
            "",
        )
        .unwrap();
        assert_eq!(stopped.subagents, ["a1892b93e88999a7d"]);
    }

    #[test]
    fn a_codex_spawn_without_a_prompt_reads_its_task_model_and_effort_from_its_agent() {
        let spawned = native(
            Provider::Codex,
            "call",
            "spawnAgent",
            "",
            r#"{"thread-a":{"agentPath":"/root/descendants_design","model":"gpt-6-luna","reasoningEffort":"low"}}"#,
        )
        .unwrap();
        assert_eq!(spawned.subagents, ["thread-a"]);
        let Kind::Spawn(spawn) = spawned.kind else {
            panic!("a spawn");
        };
        assert_eq!(spawn.agents[0].description, "Descendants design");
        assert_eq!(spawn.agents[0].prompt, Text::Inline(String::new()));
        assert_eq!(
            (spawn.model.as_str(), spawn.effort.as_str()),
            ("gpt-6-luna", "low")
        );
        for (path, task) in [
            ("/root/survey/check-links", Some("Check links")),
            ("/root/x", Some("X")),
            ("/root", None),
            ("/root/", None),
            ("/root/__", None),
            ("", None),
        ] {
            assert_eq!(
                crate::chat::codex_agent_task(path).as_deref(),
                task,
                "{path}"
            );
        }
    }

    #[test]
    fn a_codex_wait_collects_what_each_agent_last_said() {
        let waited = native(
            Provider::Codex,
            "call",
            "wait",
            "",
            r#"{"a":{"status":"completed","message":"Fixed the leak."},"b":{"status":"running","message":null},"c":{"status":"completed","message":"  "}}"#,
        )
        .unwrap();
        assert_eq!(
            waited.outcome.messages,
            [Received {
                id: "a".into(),
                from: "a".into(),
                body: "Fixed the leak.".into(),
            }]
        );
        // Other calls' agent states say how the agents stand, not what they said.
        let closed = native(
            Provider::Codex,
            "call",
            "closeAgent",
            "",
            r#"{"a":{"status":"shutdown","message":"Bye"}}"#,
        )
        .unwrap();
        assert!(closed.outcome.messages.is_empty());
    }

    #[test]
    fn a_codex_message_goes_to_the_agent_its_path_names() {
        let to = |path: &str| {
            let Some(Coordination {
                kind: Kind::Message(message),
                subagents,
                ..
            }) = native(
                Provider::Codex,
                "call",
                "sendMessage",
                "",
                &format!(r#"{{"thread-a":{{"agentPath":"{path}"}}}}"#),
            )
            else {
                panic!("a message");
            };
            assert_eq!(
                subagents,
                ["thread-a"],
                "it still reaches the agent's thread"
            );
            message.to
        };
        assert_eq!(to("/root/live_speed"), "Live speed");
        assert_eq!(to("/root"), "the main conversation");
    }

    /// OMP's agents reach each other through `hub`, which also runs
    /// processes; only the first is coordination.
    #[test]
    fn omp_hub_calls_read_as_messages_and_waits() {
        let hub = |input: Value, output: &str| omp("hub", &input.to_string(), output);
        let sent = hub(
            serde_json::json!({"i":"Tell it","op":"send","to":"Parser","message":"Use **spans**"}),
            "Delivered to 1 peer(s):\n- Parser: injected",
        )
        .unwrap();
        assert_eq!(
            sent.kind,
            Kind::Message(Outbound {
                kind: OutboundKind::Send,
                to: "Parser".into(),
                body: Text::Inline("Use **spans**".into()),
                summary: String::new(),
                waits: false,
            })
        );
        assert_eq!(sent.subagents, ["Parser"]);
        assert_eq!(sent.outcome.delivery, Some(Delivery::Sent));
        let send = |output| {
            let input = serde_json::json!({"op":"send","to":"Main","message":"Hi"});
            hub(input, output).unwrap()
        };
        assert!(matches!(&send("").kind, Kind::Message(to) if to.to == "parent"));
        assert!(send("").subagents.is_empty());
        let refused =
            send("No recipients received the message.\n- Main: failed — It has no live session.");
        assert_eq!(refused.outcome.delivery, None);
        assert_eq!(
            refused.outcome.error.as_deref(),
            Some("It has no live session.")
        );
        let asked = hub(
            serde_json::json!({"op":"send","to":"Parser","message":"Ready?","await":true}),
            "Delivered to 1 peer(s):\n- Parser: revived\n\nReply from Parser:\nYes.\n\nAll done.",
        )
        .unwrap();
        assert!(matches!(&asked.kind, Kind::Message(to) if to.waits));
        assert_eq!(asked.outcome.delivery, Some(Delivery::Resumed));
        assert_eq!(asked.outcome.messages[0].body, "Yes.\n\nAll done.");

        let waited = hub(
            serde_json::json!({"op":"wait","ids":["Parser","bg_1"]}),
            "## Completed (2)\n\n### Parser [task] — failed\nLabel: Parser\n\
             Error: <task-result id=\"Parser\" agent=\"task\" status=\"failed (exit 1)\" duration=\"1s\">\n\
             <error>It ran out.</error>\n<output>\nHalf.\n</output>\n</task-result>\n\n\
             ### bg_1 [bash] — completed\nLabel: make check\n```\nAll pass\n```",
        )
        .unwrap();
        assert_eq!(
            waited.kind,
            Kind::Act(Act::Wait {
                agents: vec!["Parser".into()]
            })
        );
        let came: Vec<_> = waited
            .outcome
            .messages
            .iter()
            .map(|message| (message.from.as_str(), message.body.as_str()))
            .collect();
        assert_eq!(
            came,
            [
                ("Parser", "This agent failed.\n\nIt ran out.\n\nHalf."),
                ("make check", "All pass"),
            ]
        );
        assert!(waited.output_is_agent_states());
        // Only the report says that anything but an agent still runs.
        for (kind, said_elsewhere) in [("bash", false), ("eval", false), ("task", true)] {
            let report = format!(
                "## Completed (1)\n\n### bg_1 [bash] — completed\nLabel: ls\n```\na\n```\n\n\
                 ## Still Running (1)\n\n- `other` [{kind}] — sleep"
            );
            let input = serde_json::json!({"op":"wait","ids":["Parser","bg_1","other"]});
            let waited = hub(input, &report).unwrap();
            assert_eq!(waited.output_is_agent_states(), said_elsewhere, "{kind}");
        }
        let message = hub(
            serde_json::json!({"op":"wait"}),
            "[a1b2] Parser (reply to c3d4): Two: done",
        )
        .unwrap();
        assert_eq!(message.outcome.messages[0].from, "Parser");
        assert_eq!(message.outcome.messages[0].body, "Two: done");

        // Commands and processes are no agents.
        for input in [
            serde_json::json!({"op":"wait","ids":["bg_1"]}),
            serde_json::json!({"op":"wait","name":"server","for":"ready"}),
            serde_json::json!({"op":"send","name":"server","text":"q"}),
            serde_json::json!({"op":"logs","name":"server"}),
        ] {
            assert_eq!(hub(input, "## Still Running (1)"), None);
        }
    }

    #[test]
    fn codex_and_omp_calls_name_the_agents_they_reach() {
        let spawned = native(
            Provider::Codex,
            "call",
            "spawnAgent",
            "Write the tests",
            r#"{"thread-a":{"status":"running"}}"#,
        )
        .unwrap();
        assert_eq!(spawned.subagents, ["thread-a"]);
        assert!(spawned.is_card());
        let waited = native(Provider::Codex, "call", "wait", "", r#"{"a":{},"b":{}}"#).unwrap();
        assert_eq!(
            waited.kind,
            Kind::Act(Act::Wait {
                agents: vec!["a".into(), "b".into()]
            })
        );
        // The collaboration tools Codex added later read as what they do,
        // not as raw tool calls.
        let states = r#"{"thread-a":{"status":"running"}}"#;
        for (name, kind) in [
            ("sendMessage", OutboundKind::Send),
            ("followupTask", OutboundKind::Prompt),
        ] {
            let Some(Coordination {
                kind: Kind::Message(message),
                ..
            }) = native(Provider::Codex, "call", name, "Check the docs", states)
            else {
                panic!("{name} is a message");
            };
            assert_eq!(
                (message.kind, message.to.as_str()),
                (kind, "thread-a"),
                "{name}"
            );
        }
        assert_eq!(
            native(Provider::Codex, "call", "interruptAgent", "", states)
                .unwrap()
                .kind,
            Kind::Act(Act::Interrupt {
                agent: "thread-a".into()
            })
        );
        assert_eq!(
            native(Provider::Codex, "call", "listAgents", "", "{}")
                .unwrap()
                .kind,
            Kind::Act(Act::Agents)
        );
        // Their output is the agents' state map, which is not shown as text,
        // whatever the call did: a launch's and a message's too.
        for name in ["interruptAgent", "sendMessage", "spawnAgent", "wait"] {
            assert!(
                native(Provider::Codex, "call", name, "Check the docs", states)
                    .unwrap()
                    .output_is_agent_states(),
                "{name}"
            );
        }
        // What Codex said of an agent that failed is the one thing in the
        // map for a reader, as why the call failed; a wait collects it as
        // the agent's last words instead.
        let errored =
            r#"{"thread-a":{"status":{"type":"errored"},"message":"Model quota\n exceeded"}}"#;
        for (name, said) in [
            ("spawnAgent", Some("Model quota exceeded")),
            ("sendMessage", Some("Model quota exceeded")),
            ("wait", None),
        ] {
            let read = native(Provider::Codex, "call", name, "", errored).unwrap();
            assert_eq!(read.outcome.agent_error.as_deref(), said, "{name}");
            assert_eq!(read.outcome.error, None, "{name}: no failure of its own");
        }
        assert_eq!(
            native(Provider::Codex, "call", "spawnAgent", "", states)
                .unwrap()
                .outcome
                .agent_error,
            None
        );
        let both = r#"{"thread-a":{"status":"errored","message":"Model quota exceeded"},"thread-b":{"status":"notFound","message":"No such agent"}}"#;
        assert_eq!(
            native(Provider::Codex, "call", "closeAgent", "", both)
                .unwrap()
                .outcome
                .agent_error
                .as_deref(),
            Some("Model quota exceeded; No such agent"),
            "several agents' reasons are one line"
        );
        // A call that failed before it reached an agent leaves its reason
        // alone; a map cut short is not one.
        for (output, said) in [
            ("no such agent", Some("no such agent")),
            (r#"{"thread-a":{"status":"errored","mess"#, None),
        ] {
            let read = native(Provider::Codex, "call", "wait", "", output).unwrap();
            assert_eq!(read.outcome.agent_error.as_deref(), said);
        }
        // An output that is no such map, as an error's words, is for a
        // reader, and no other provider's output is a state map.
        assert!(
            !native(
                Provider::Codex,
                "call",
                "spawnAgent",
                "Check the docs",
                "collab spawn failed: agent thread limit reached"
            )
            .unwrap()
            .output_is_agent_states()
        );
        assert!(
            !native(
                Provider::Claude,
                "call",
                "Agent",
                r#"{"prompt":"Check the docs","run_in_background":true}"#,
                "Async agent launched successfully.\nagentId: a1"
            )
            .unwrap()
            .output_is_agent_states()
        );
        // `task` is OMP's launcher, and only OMP's.
        let input = r#"{"i":"Split the work","context":"Shared notes","tasks":[{"name":"Docs","agent":"task","task":"Write docs"},{"name":"Tests","agent":"task","task":"Write tests"}]}"#;
        assert!(native(Provider::Claude, "call", "task", input, "").is_none());
        let tasks = native(Provider::Omp, "call", "task", input, "").unwrap();
        assert_eq!(tasks.subagents, ["Docs", "Tests"]);
        let Kind::Spawn(spawn) = tasks.kind else {
            panic!("a task call is a spawn");
        };
        assert_eq!(
            (spawn.agents.len(), spawn.brief.as_str()),
            (2, "Shared notes")
        );
        // A job's name is the ID it is listed under, not what it goes by.
        assert!(spawn.agents.iter().all(|agent| agent.name.is_empty()));
    }

    #[test]
    fn muse_subagent_and_peer_tools_are_recognized() {
        let spawn = native(
            Provider::Muse,
            "tool:call-1",
            "subagent_spawn",
            r#"{"task_name":"verifier","objective":"Check the diff","subagent_type":"reviewer","model":"muse-spark-1.2"}"#,
            r#"{"subagent_id":"sub-123","agent_path":"/root/verifier"}"#,
        )
        .expect("subagent_spawn");
        assert_eq!(
            spawn.subagents,
            ["tool:call-1", "sub-123", "/root/verifier"]
        );
        let Kind::Spawn(sp) = spawn.kind else {
            panic!("expected spawn");
        };
        assert_eq!(sp.model, "muse-spark-1.2");
        assert_eq!(sp.agents.len(), 1);
        assert_eq!(sp.agents[0].name, "verifier");
        assert_eq!(sp.agents[0].kind, "reviewer");
        assert_eq!(sp.agents[0].prompt, Text::Inline("Check the diff".into()));

        let msg = native(
            Provider::Muse,
            "tool:call-2",
            "subagent_send_message",
            r#"{"subagent_id":"sub-123","message":"Focus on error paths","interrupt":true}"#,
            r#"{"status":"queued"}"#,
        )
        .expect("subagent_send_message");
        assert_eq!(msg.subagents, ["sub-123"]);
        assert_eq!(msg.outcome.delivery, Some(Delivery::Queued));
        assert!(matches!(
            msg.kind,
            Kind::Message(Outbound {
                kind: OutboundKind::Prompt,
                ref to,
                ref body,
                ..
            }) if to == "sub-123" && *body == Text::Inline("Focus on error paths".into())
        ));

        let wait = native(
            Provider::Muse,
            "tool:call-3",
            "subagent_wait",
            r#"{"subagent_id":"sub-123","timeout_ms":30000}"#,
            r#"{"subagent_id":"sub-123","summary":"All 12 tests passed"}"#,
        )
        .expect("subagent_wait");
        assert_eq!(
            wait.kind,
            Kind::Act(Act::Wait {
                agents: vec!["sub-123".into()]
            })
        );
        assert!(wait.output_is_agent_states());
        assert_eq!(wait.outcome.messages.len(), 1);
        assert_eq!(wait.outcome.messages[0].body, "All 12 tests passed");

        let read_result = native(
            Provider::Muse,
            "tool:call-4",
            "subagent_read_result",
            r#"{"agent_path":"/root/verifier"}"#,
            r#"{"subagent_id":"sub-123","final_answer":"No issues found."}"#,
        )
        .expect("subagent_read_result");
        assert_eq!(read_result.outcome.messages[0].body, "No issues found.");

        let status = native(
            Provider::Muse,
            "tool:call-5",
            "subagent_status",
            r#"{"subagent_id":"sub-123"}"#,
            "{}",
        )
        .expect("subagent_status");
        assert_eq!(
            status.kind,
            Kind::Act(Act::Status {
                agents: vec!["sub-123".into()]
            })
        );
        let status_all = native(
            Provider::Muse,
            "tool:call-5b",
            "subagent_status",
            "{}",
            "{}",
        )
        .expect("subagent_status all");
        assert_eq!(status_all.kind, Kind::Act(Act::Agents));

        let cancel = native(
            Provider::Muse,
            "tool:call-6",
            "subagent_cancel",
            r#"{"subagent_id":"sub-123","reason":"No longer needed"}"#,
            "{}",
        )
        .expect("subagent_cancel");
        assert_eq!(
            cancel.kind,
            Kind::Act(Act::Close {
                agents: vec!["sub-123".into()]
            })
        );

        let peer = native(
            Provider::Muse,
            "tool:call-7",
            "send_session_message",
            r#"{"target_session_id":"peer-1","message":"Ready to merge"}"#,
            r#"{"ok":true}"#,
        )
        .expect("send_session_message");
        assert_eq!(peer.outcome.delivery, Some(Delivery::Sent));
        assert!(matches!(
            peer.kind,
            Kind::Message(Outbound {
                kind: OutboundKind::Send,
                ref to,
                ref body,
                ..
            }) if to == "peer-1" && *body == Text::Inline("Ready to merge".into())
        ));

        let peers = native(
            Provider::Muse,
            "tool:call-8",
            "list_peer_sessions",
            "{}",
            "[]",
        )
        .expect("list_peer_sessions");
        assert_eq!(peers.kind, Kind::Act(Act::Sessions));
    }
}
