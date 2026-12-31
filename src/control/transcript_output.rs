//! Output phrases and receipt types used by the CLI and transcript interpretation.
#[cfg(any(test, feature = "ui", feature = "test-support"))]
use crate::chat::coordination::{Receipt, Received};
use crate::{
    agent_execution::mailbox::{Handoff, Party, Reach, Sent, State as MessageState},
    model::{ChannelId, TerminalId},
};

/// The channel an accepted agent went to, when that is not the caller's own
/// view: the place someone reading the caller's conversation has to look.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlacedIn {
    pub channel: ChannelId,
    /// Absent when the channel could not be read after the acceptance.
    pub title: Option<String>,
}
/// How the line naming an agent's channel begins: `In channel "Title" (ID)`,
/// or `In channel ID` where the title could not be read.
pub const PLACED_IN: &str = "In channel ";

/// What follows [`PLACED_IN`] on the line naming the placement.
#[cfg(any(test, feature = "ui", feature = "test-support"))]
fn read_placed_in(named: &str) -> Option<PlacedIn> {
    if let Ok(channel) = named.parse() {
        return Some(PlacedIn {
            channel,
            title: None,
        });
    }
    let (title, channel) = named.strip_suffix(')')?.rsplit_once(" (")?;
    Some(PlacedIn {
        channel: channel.parse().ok()?,
        title: Some(serde_json::from_str(title).ok()?),
    })
}
/// What follows what an agent did to a bot, on the line that says so.
const BY_AN_AGENT: &str = " by the agent “";

/// The line that says what agents changed about a bot, which is `now`, as in
/// `Changed by the agent “Fix the sidebar” 5 min ago: instructions, model`.
pub fn changed_bot_line(
    change: &crate::automations::AgentChange,
    now: &crate::automations::Definition,
    ago: &str,
) -> String {
    let mut line = format!(
        "{}{BY_AN_AGENT}{}”{} {ago}",
        change.did(now),
        crate::hidden_text::shown_line(&change.name),
        change.others(),
    );
    let settings = crate::automations::difference::changed_settings(&change.saved, now);
    if !settings.is_empty() {
        line.push_str(": ");
        line.push_str(&settings);
    }
    line
}

/// The bot that a command's `output` says an agent changed: its ID heads the
/// first line, its name is the second, and a later one is a
/// [`changed_bot_line`].
#[cfg(any(test, feature = "ui", feature = "test-support"))]
pub fn read_changed_bot(output: &str) -> Option<crate::chat::coordination::ChangedBot> {
    let mut lines = output.trim_start().lines();
    let id = lines.next()?.split_once('\t')?.0.parse().ok()?;
    let name = lines.next()?.to_owned();
    lines.find_map(|line| {
        let (did, rest) = line.split_once(BY_AN_AGENT)?;
        if did.contains(' ') && !did.ends_with("urned off") {
            return None;
        }
        // The agent's name may hold anything, and what follows it can't.
        let (_, after) = rest.rsplit_once('”')?;
        Some(crate::chat::coordination::ChangedBot {
            id,
            name: name.clone(),
            did: did.to_owned(),
            settings: after
                .split_once(": ")
                .map(|(_, settings)| settings.to_owned())
                .unwrap_or_default(),
        })
    })
}

/// What a sent line's recipient needed first, on a line of its own after it.
pub const CHAT_REOPENED: &str = "Its chat had stopped, so cagents reopened it to take the message.";
/// The heading of the messages that ended a wait early.
pub const ARRIVED: &str = "Messages arrived while waiting:";
/// What a failed wait for an accepted run says of it, after why it failed:
/// `…; work was accepted as agent AGENT run RUN …`.
pub const WORK_ACCEPTED: &str = "; work was accepted as agent ";
/// What a message's failed request says when its answer was lost: the daemon
/// may have taken the message before the connection ended.
pub const MAY_HAVE_BEEN_SENT: &str = "the message may or may not have been sent";

/// The run a failed wait left behind, whose error is `line`.
#[cfg(any(test, feature = "ui", feature = "test-support"))]
fn read_work_accepted(line: &str) -> Option<crate::chat::coordination::Run> {
    let (_, accepted) = line.split_once(WORK_ACCEPTED)?;
    let (agent, _) = accepted.split_once(" run ")?;
    let agent: crate::model::AgentId = agent.parse().ok()?;
    Some(crate::chat::coordination::Run {
        agent: crate::agent_execution::mailbox::short(agent),
        ..Default::default()
    })
}

/// The agent and run an acceptance line names.
#[cfg(any(test, feature = "ui", feature = "test-support"))]
fn read_accepted(line: &str) -> Option<(&str, &str)> {
    let (agent, run) = line
        .strip_prefix("Accepted agent ")
        .or_else(|| line.strip_prefix("Already accepted agent "))?
        .split_once(" run ")?;
    // How the run starts can follow: `; no agent slot is free`.
    let end = run
        .find(|next: char| !next.is_ascii_alphanumeric() && next != '-')
        .unwrap_or(run.len());
    Some((agent, &run[..end]))
}

/// Whether `line` tells how the run whose acceptance line is `accepted` went,
/// or that the wait for it failed, as the command that started it prints last.
#[cfg(any(test, feature = "ui", feature = "test-support"))]
pub fn settles(line: &str, accepted: &str) -> bool {
    let Some((agent, run)) = read_accepted(accepted) else {
        return false;
    };
    read_work_accepted(line).is_some()
        || line
            .strip_prefix("agent ")
            .and_then(|line| line.strip_prefix(agent)?.strip_prefix(" ("))
            .and_then(|line| line.split_once(" run ")?.1.strip_prefix(run))
            .is_some_and(|state| state.starts_with(' ') && read_run(line).is_some())
}

/// The run in the acceptance or status line printed by the CLI, or in the
/// error of a wait that lost it.
#[cfg(any(test, feature = "ui", feature = "test-support"))]
pub fn read_run(output: &str) -> Option<crate::chat::coordination::Run> {
    let head = output.lines().next()?;
    // Notes about the run follow its first line, up to the result.
    let placed_in = output
        .lines()
        .skip(1)
        .take_while(|line| !line.is_empty())
        .find_map(|line| read_placed_in(line.strip_prefix(PLACED_IN)?));
    if let Some((agent, _)) = read_accepted(head) {
        // A wait for an agent slot says so at once and how the run went last.
        let settled = output
            .match_indices('\n')
            .map(|(at, _)| &output[at + 1..])
            .find(|rest| settles(rest.lines().next().unwrap_or_default(), head))
            .and_then(read_run);
        if let Some(settled) = settled {
            return Some(crate::chat::coordination::Run {
                placed_in: settled.placed_in.or(placed_in),
                ..settled
            });
        }
        return Some(crate::chat::coordination::Run {
            agent: agent.into(),
            state: None,
            timed_out: false,
            result: String::new(),
            placed_in,
            ..Default::default()
        });
    }
    if let Some(lost) = read_work_accepted(head) {
        return Some(lost);
    }
    let (agent, rest_of_head) = head.strip_prefix("agent ")?.split_once(' ')?;
    let (provider, after_run) = rest_of_head.split_once(" run ")?;
    let provider = provider.strip_prefix('(')?.strip_suffix(')')?;
    let (_, state) = after_run.split_once(' ')?;
    let (state, timed_out) = match state.strip_suffix(" (wait timed out)") {
        Some(state) => (state, true),
        None => (state, false),
    };
    // How its provider ended can follow: `Failed (exit 3)`.
    let state = state.split_once(" (").map_or(state, |(state, _)| state);
    use crate::agent_execution::State;
    let state = [
        State::Accepted,
        State::Running,
        State::Waiting,
        State::Succeeded,
        State::Failed,
        State::Cancelled,
        State::Interrupted,
    ]
    .into_iter()
    .find(|candidate| format!("{candidate:?}") == state)?;
    // The result follows the first blank line, up to any messages that
    // arrived during the wait.
    let status = output
        .split_once(ARRIVED)
        .map_or(output, |(status, _)| status);
    let result = status.split_once("\n\n").map_or("", |(_, result)| result);
    Some(crate::chat::coordination::Run {
        agent: agent.into(),
        provider: provider.into(),
        state: Some(state),
        timed_out,
        result: result.trim().into(),
        placed_in,
        ..Default::default()
    })
}
/// When a sent message reaches its recipient, as a sent line tells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arrival {
    /// A live conversation receives it once it is idle.
    WhenIdle,
    /// A live conversation at work received it into its running turn.
    Steered,
    /// An idle live conversation received it as its next prompt.
    Prompted,
    /// A live conversation at work holds it for the turn it is working on,
    /// which takes it at its next step.
    NextStep,
    /// A live conversation was handed it, and has yet to say it took it.
    Handed,
    /// A session in a terminal reads it with `cagents inbox`.
    Inbox,
    /// The agent of a session in a terminal, at work, receives it through
    /// cagents' hook before its next step.
    Hooked,
    /// The agent of a session in a terminal receives it through cagents'
    /// hook before its next step once it is at work again.
    HookedWhenWorking,
    /// No session of it runs; the next to start receives it.
    NextSession,
    /// The user, outside every session, reads it with `cagents inbox`.
    User,
    /// The agent cagents hosts for it took it as a run, which started now.
    Started,
    /// That agent takes it as its next run once its current work ends.
    Queued,
    /// That agent takes it as a run once the messages sent to it earlier have
    /// become runs.
    Behind,
    /// Every agent slot is taken; that agent takes it as a run once one frees.
    NoSlot,
    /// That agent received it as a run, which ended without finishing.
    Ended,
    /// That agent took it as a run, which ended with no proof of whether the
    /// agent received it.
    Unknown,
    /// That agent took it as a run, which ended with no proof of whether the
    /// run received it, but the agent read it with `cagents inbox` meanwhile.
    Read,
}

impl Arrival {
    /// How `sent`, which `agent` took as its recipient agent, arrives. A
    /// live conversation the daemon handed it to took it as `taken` says.
    /// A receipt from before that was said instead tells it by the message's
    /// state and the conversation's, `recipient`: at work on the turn the
    /// message went into, or idle.
    pub fn of(
        sent: &Sent,
        agent: Option<&Handoff>,
        recipient: Option<crate::agent::ActivityState>,
        taken: Option<crate::agent_execution::mailbox::Taken>,
    ) -> Self {
        use crate::agent_execution::Start;
        use crate::agent_execution::mailbox::Taken;
        match (agent, sent.reach, sent.message.to.lineage) {
            (
                Some(Handoff::Run {
                    start: Start::Sent { .. },
                    ..
                }),
                ..,
            ) => Arrival::Started,
            (
                Some(
                    Handoff::Run {
                        start: Start::Queued { .. },
                        ..
                    }
                    | Handoff::Waiting { .. },
                ),
                ..,
            ) => Arrival::Queued,
            (Some(Handoff::Behind { .. }), ..) => Arrival::Behind,
            (Some(Handoff::NoSlot { .. }), ..) => Arrival::NoSlot,
            (Some(Handoff::Ended { .. }), ..) => Arrival::Ended,
            // The receipt of a daemon that knows it says the agent read it.
            (Some(Handoff::Unknown { .. }), ..) if sent.message.state == MessageState::Read => {
                Arrival::Read
            }
            (Some(Handoff::Unknown { .. }), ..) => Arrival::Unknown,
            (_, _, None) => Arrival::User,
            // Sent before, and asked about again since.
            (None, ..) if sent.message.state == MessageState::Read => Arrival::Read,
            (_, Reach::Conversation, _) if taken.is_some() => match taken {
                Some(Taken::Steered) => Arrival::Steered,
                Some(Taken::Prompted) => Arrival::Prompted,
                Some(Taken::NextStep) => Arrival::NextStep,
                Some(Taken::Unconfirmed) | None => Arrival::Handed,
            },
            (_, Reach::Conversation, _) if sent.message.state == MessageState::Delivered => {
                if recipient.is_some_and(crate::agent::ActivityState::goes_on) {
                    Arrival::Steered
                } else {
                    Arrival::Prompted
                }
            }
            // The conversation that received it has closed since.
            _ if sent.message.state == MessageState::Delivered => Arrival::Prompted,
            (_, Reach::Conversation, _) => Arrival::WhenIdle,
            (_, Reach::Inbox, _) => Arrival::Inbox,
            (_, Reach::Hooked, _) if recipient == Some(crate::agent::ActivityState::Working) => {
                Arrival::Hooked
            }
            (_, Reach::Hooked, _) => Arrival::HookedWhenWorking,
            (_, Reach::Offline, _) => Arrival::NextSession,
        }
    }
}

/// Name the live session selected at send time while the pending message
/// still addresses the lineage. Offline and older receipts use that address.
pub fn receipt_recipient_label(sent: &Sent, live: Option<(TerminalId, Option<&str>)>) -> String {
    let to = &sent.message.to;
    match live {
        Some((id, title)) if sent.reach != Reach::Offline => Party {
            lineage: to.lineage,
            session: Some(id),
            title: title.map(str::to_owned).or_else(|| to.title.clone()),
            device: None,
        }
        .label(),
        _ => to.label(),
    }
}

/// How a sent line says a message will arrive, which is also how a
/// transcript reading the line back tells them apart.
pub fn arrival_phrase(arrival: Arrival) -> &'static str {
    match arrival {
        Arrival::User => "the user reads it with `cagents inbox`",
        Arrival::WhenIdle => "it arrives as soon as that conversation is idle",
        Arrival::Steered => "that conversation received it into the turn it is working on",
        Arrival::Prompted => "that conversation received it as its next prompt",
        Arrival::NextStep => {
            "handed to that conversation; it arrives at the next step of the turn it is working on"
        }
        Arrival::Handed => {
            "handed to that conversation, which has yet to confirm it; it is given only once, so there is no need to send it again"
        }
        Arrival::Inbox => "that session runs in a terminal and reads it with `cagents inbox`",
        Arrival::Hooked => {
            "that session runs in a terminal; its agent receives it before its next step"
        }
        Arrival::HookedWhenWorking => {
            "that session runs in a terminal; its agent receives it before its next step once it is at work"
        }
        Arrival::NextSession => "no session of it runs now; the next one to start receives it",
        Arrival::Started => "that agent started a run with it now",
        Arrival::Queued => "that agent takes it as its next run once its current work ends",
        Arrival::Behind => "that agent takes it as a run after the messages sent to it earlier",
        Arrival::NoSlot => "every agent slot is taken; that agent takes it as a run once one frees",
        Arrival::Ended => "that agent received it as a run, which has ended",
        Arrival::Unknown => "whether that agent received it is unknown",
        Arrival::Read => "that agent read it with `cagents inbox`",
    }
}

/// The receipt in a sent or replied line.
#[cfg(any(test, feature = "ui", feature = "test-support"))]
pub fn read_sent_line(line: &str) -> Option<Receipt> {
    // An ask that timed out reports its sent line as part of the error.
    let line = line.strip_prefix("cagents: ").unwrap_or(line);
    let rest = line
        .strip_prefix("Sent ")
        .or_else(|| line.strip_prefix("Replied "))?;
    let (message, rest) = rest.split_once(" to ")?;
    let (recipient, arrival) = [
        Arrival::WhenIdle,
        Arrival::Steered,
        Arrival::Prompted,
        Arrival::NextStep,
        Arrival::Handed,
        Arrival::Inbox,
        Arrival::Hooked,
        Arrival::HookedWhenWorking,
        Arrival::NextSession,
        Arrival::User,
        Arrival::Started,
        Arrival::Queued,
        Arrival::Behind,
        Arrival::NoSlot,
        Arrival::Ended,
        Arrival::Unknown,
        Arrival::Read,
    ]
    .into_iter()
    .find_map(|arrival| {
        let recipient = rest
            .strip_suffix(arrival_phrase(arrival))?
            .strip_suffix("; ")?;
        Some((recipient, arrival))
    })?;
    Some(Receipt {
        message: message.into(),
        recipient: recipient.into(),
        arrival,
    })
}

/// The messages in the CLI’s human-readable output.
#[cfg(any(test, feature = "ui", feature = "test-support"))]
pub fn read_messages(output: &str) -> Vec<Received> {
    let mut messages: Vec<Received> = Vec::new();
    let mut open = false;
    for line in output.lines() {
        if open && let Some(body) = line.strip_prefix("  ") {
            let message = messages.last_mut().expect("an open message");
            if !message.body.is_empty() {
                message.body.push('\n');
            }
            message.body.push_str(body);
            continue;
        }
        open = false;
        let Some((id, from)) = line.split_once("  from ") else {
            continue;
        };
        if id.is_empty() || id.contains(char::is_whitespace) {
            continue;
        }
        let from = from
            .strip_suffix(" (waiting for your reply)")
            .unwrap_or(from);
        let from = from
            .rsplit_once(", replying to ")
            .map_or(from, |(from, _)| from);
        messages.push(Received {
            id: id.into(),
            from: from.into(),
            body: String::new(),
        });
        open = true;
    }
    messages
}
