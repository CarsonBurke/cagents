//! Grouping a flat transcript into the stretches of work a reader perceives.
//!
//! A provider hands us an ordered list of items and no notion of a turn. The
//! consequence on screen was that one assistant response arrived as three
//! sibling rows, each captioned with the provider's name, with nothing to say
//! they belonged together or which of them was the answer. Grouping is purely
//! a presentation concern - it needs no provider support, only the order the
//! items already arrive in - so it lives here rather than on the wire.
//!
//! A group is one stretch of work, not a whole exchange. Grouping only on the
//! reader's messages meant an hour-long session with a single prompt collapsed
//! into one strip captioned "217 steps": everything the agent said in between
//! was inside a group whose header the reader had to open to find out what had
//! happened since. A group therefore ends wherever the agent hands control
//! back - it says something to the reader, or asks them something - and the
//! work that follows belongs to the next group.

use super::coordination::{Coordinated, MessageRun};
use super::disclosure::Status;
use super::tool_title::{Title, verb};
use crate::chat::command_reading::{self, Reading};
use crate::chat::{self, Item, ItemContent, Phase, Role, ToolStatus};
use std::{
    borrow::{Borrow, Cow},
    collections::{HashMap, HashSet},
};

/// Where an item belongs inside its group.
///
/// The four roles read very differently and must not share a treatment:
/// `Step` is what the agent did, `Thinking` is it reasoning about what to do,
/// `Commentary` is it narrating while it worked, and `Prose` is what the user
/// asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Slot {
    /// A command, tool call, file change, or search.
    Step,
    /// Reasoning streams inline and collapses behind a disclosure when done.
    Thinking,
    /// Progress narration, and the session notices the harness sends
    /// alongside it. Measured over this workstation's Codex history narration
    /// outnumbers answers roughly seven to one, so it has to recede.
    Commentary,
    /// The answer, or a user message.
    Prose,
    /// A message to another agent, or agents started on a prompt: a step,
    /// drawn as a card among the prose for the words it carries.
    Card,
}

/// One transcript item placed within a group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Placed {
    /// Index into the snapshot's item list. An index rather than an owned id
    /// because the previous view cloned every item's id three to seven times
    /// per frame purely to address it.
    pub(super) index: usize,
    pub(super) slot: Slot,
}

/// One stretch of work: what prompted it, what the agent did, and what it said
/// about it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Turn {
    /// The user message that opened the group, in the order its parts
    /// arrived. Empty for work the agent started on its own - a resumed
    /// session's history, a provider greeting, or anything it did after it
    /// last spoke. More than one entry because a single message is not a
    /// single item: a prompt with two attachments reaches the transcript as
    /// three `Role::User` items.
    pub(super) prompt: Vec<usize>,
    pub(super) steps: Vec<Placed>,
    pub(super) prose: Vec<Placed>,
    /// Stretches of reasoning with nothing to read that took long enough to
    /// account for, where they fell among the steps. An open strip lists
    /// them so its total does not hide that much of it was thinking.
    pub(super) pauses: Vec<Pause>,
    /// Set while any step in this group is still running, which is what marks
    /// the live group without needing a separate global flag.
    pub(super) running: bool,
    /// Set while the agent, at work on nothing else, thinks with nothing to
    /// show after this group's steps: the group is running on that thought.
    pub(super) thinking: bool,
    /// Whether this group holds the newest step still running anywhere in the
    /// transcript. Older running groups, such as one waiting on a background
    /// command, leave the activity indicator to newer work.
    pub(super) newest_running: bool,
    /// A failure anywhere in the group, or its last resolved state otherwise.
    /// Collapsing the group must not hide a failed step behind later success.
    pub(super) outcome: Option<ToolStatus>,
    /// How many of the group's steps failed, and how many were refused. A
    /// collapsed strip counts them, so one failure among several steps does
    /// not read as if every step had failed, nor a refusal before later
    /// success go unsaid.
    failed: usize,
    denied: usize,
    /// When this stretch of work began, by its earliest first observation,
    /// and its latest observation. An earlier item can finish after later
    /// items appeared; for a running group this is the last sign of life.
    span: Span,
    /// The span before its latest message card, which the group returns to
    /// when that message leaves it for the messages after it.
    before_card: Span,
    /// What the group took in since that card, such as hidden thinking,
    /// which leaves with the message for the run it starts.
    since_card: Span,
    /// The span before the thoughts drawn after its prose, which leave for
    /// the work they lead to when that work opens a group of its own.
    before_thoughts: Span,
    /// The key the reader's disclosure choice is stored under, and the
    /// collapsed strip's own line. Both are formed here, once per snapshot,
    /// because the view draws them on every frame and they change only when
    /// the transcript does.
    ///
    /// The key is the id of the item that started the group, taken when the
    /// group is created and never revised. A group has no identity of its own -
    /// it is derived from item order on every snapshot - and the reader's
    /// choice to open its steps survives ordinary appended items and status
    /// updates. A tool after narration opens its own group, keyed by that tool,
    /// so adding more prose never moves an existing tool strip's identity.
    pub(super) key: String,
    pub(super) summary: String,
    /// Whether the group's steps are messages to other agents and nothing
    /// else: several sent one after another, which fold into one row as
    /// other steps do. One message alone is a card among the prose.
    pub(super) messages: bool,
    /// The reports this group's launches came back with, each as the index
    /// of the launch and of the report: the launch's row is the agent's one
    /// row, which says how the agent stands and holds what it reported, so
    /// the report draws no row of its own.
    pub(super) reports: Vec<(usize, usize)>,
    /// The listed agents this group's launches started, each drawn as that
    /// agent's one row.
    pub(super) helpers: Vec<String>,
}

impl Turn {
    /// A fast structural hash of this grouped turn, used by the transcript
    /// descriptor cache to detect unchanged turns when `turns` is regrouped.
    pub(super) fn structure_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = crate::fingerprint::hasher();
        self.hash(&mut hasher);
        hasher.finish()
    }

    /// Opens a group whose first item is `index`, taken as its prompt when
    /// `prompt` is set and as its first activity otherwise.
    fn opened<T: Borrow<Item>>(items: &[T], index: usize, prompt: bool) -> Self {
        let item = items.get(index).map(Borrow::borrow);
        Self {
            prompt: if prompt { vec![index] } else { Vec::new() },
            steps: Vec::new(),
            prose: Vec::new(),
            pauses: Vec::new(),
            running: false,
            thinking: false,
            newest_running: false,
            outcome: None,
            failed: 0,
            denied: 0,
            span: item.map(Span::of).unwrap_or_default(),
            before_card: Span::default(),
            since_card: Span::default(),
            before_thoughts: Span::default(),
            key: item.map(|item| item.id.clone()).unwrap_or_default(),
            summary: String::new(),
            messages: false,
            reports: Vec::new(),
            helpers: Vec::new(),
        }
    }

    /// The glyph and tone a collapsed strip reports for this group.
    ///
    /// A live group reports that it is live, whatever its finished steps did:
    /// a reader deciding whether to wait needs that before they need a
    /// verdict, and the step that failed still says so on its own row.
    ///
    /// A failure is never hidden, but the full error mark is kept for a
    /// group in which every step failed; where others did not, the mark is
    /// the partial one, so a strip with one failure among many steps does not
    /// look like one in which nothing worked.
    ///
    /// `None` when nothing has reported a status at all, which is the opening
    /// seconds of most groups: the first thing a provider sends is reasoning,
    /// and reasoning carries no status. Claiming success there - which a
    /// checkmark does - is a claim about work that has not happened yet.
    pub(super) fn glyph(&self) -> Option<Status> {
        if self.running {
            return Some(ToolStatus::Running.into());
        }
        if self.partly_failed() {
            return Some(Status::PartlyFailed);
        }
        // A refusal is not hidden behind later success, nor behind a stop
        // or an unreported end. Work still waiting on the background keeps
        // its mark, since the group has not finished.
        if self.denied > 0 && self.failed == 0 && self.outcome != Some(ToolStatus::Waiting) {
            return Some(ToolStatus::Denied.into());
        }
        self.outcome.map(Status::from)
    }

    /// Whether some of the group's steps failed and others went through.
    /// Refused steps did not, so failures and refusals that cover every
    /// step keep the full error mark.
    fn partly_failed(&self) -> bool {
        self.failed > 0 && self.failed + self.denied < self.work().count()
    }

    /// The group's steps that did something, without the thoughts listed
    /// among them: what its line counts and names.
    pub(super) fn work(&self) -> impl Iterator<Item = &Placed> {
        self.steps
            .iter()
            .filter(|placed| placed.slot != Slot::Thinking)
    }

    /// Summary line for the given subset of work steps (e.g. excluding edits
    /// already rendered beneath the strip as canonical edit diff cards).
    pub(super) fn summarize_work<'c, T: Borrow<Item>>(
        &self,
        work: &[Placed],
        items: &[T],
        presented: &impl Presented<'c>,
    ) -> String {
        let mut summary = match work {
            [] => return String::new(),
            [only] => match items.get(only.index).map(Borrow::borrow) {
                Some(item) => headline(if let Some(coordinated) = presented.coordinated(item) {
                    coordinated.summary()
                } else if let ItemContent::Tool {
                    name,
                    input,
                    status,
                    ..
                } = &item.content
                {
                    match presented.titled(item) {
                        Some(title) => title.line(),
                        None => Title::of(name, input, *status).line(),
                    }
                } else if let Some(said) = presented.read_command(item) {
                    said.line()
                } else {
                    let (verb, label) = step_title(&item.content, None);
                    if verb.is_empty() {
                        label.into_owned()
                    } else {
                        format!("{verb} {label}")
                    }
                }),
                None => "1 step".to_owned(),
            },
            steps => summarize_steps(
                steps,
                items,
                presented,
                self.failed + self.denied > 0,
                self.denied >= steps.len(),
            )
            .unwrap_or_else(|| format!("{} steps", steps.len())),
        };
        summary.push_str(&self.state_suffix());
        summary
    }

    /// When this stretch of work began, if any of its items carried a stamp.
    pub(super) fn started_at(&self) -> Option<u64> {
        self.span.start
    }

    /// How long this stretch of work has taken, in milliseconds.
    ///
    /// A finished group spans its earliest start to its latest update. A running
    /// one is measured to `now`, so the strip counts up for as long as the
    /// agent is working rather than reporting the age of its most recent
    /// frame. `None` where the store has no stamp for either end, which is how
    /// a transcript written before items carried one still renders.
    pub(super) fn working_for(&self, now: u64) -> Option<u64> {
        let start = self.span.start?;
        let end = if self.running { now } else { self.span.end? };
        Some(end.saturating_sub(start))
    }

    /// Timers use the same compact seconds/minutes notation as reasoning and
    /// individual steps. The retained cache shares the running timer cadence.
    pub(super) fn duration_label(&self, now: u64) -> Option<String> {
        self.working_for(now)
            .and_then(super::disclosure::shown_duration)
    }

    /// Fills in the summary once the group's membership is final.
    fn describe<'c, T: Borrow<Item>>(&mut self, items: &[T], presented: &impl Presented<'c>) {
        // Messages say whom they went to, what they said, and how they
        // stand together, which counts what did not go first.
        if self.messages {
            let sent = self
                .steps
                .iter()
                .filter_map(|placed| {
                    let item = items.get(placed.index)?.borrow();
                    Some((item, presented.coordinated(item)?))
                })
                .flat_map(|(item, coordinated)| {
                    coordinated.steps().iter().map(move |step| (item, step))
                });
            if let Some(run) = MessageRun::of(sent, &|_| None) {
                self.summary = run.line();
                return;
            }
        }
        // A single step names itself, because "1 step" tells the reader
        // nothing they could not see from the row's absence. Several steps are
        // counted, with a failure called out, because that is the one thing a
        // collapsed strip must not hide.
        let work: Vec<Placed> = self.work().copied().collect();
        self.summary = match work.as_slice() {
            // A group that did no work draws no strip, so it needs no line.
            [] => return,
            [only] => match items.get(only.index).map(Borrow::borrow) {
                Some(item) => headline(if let Some(coordinated) = presented.coordinated(item) {
                    coordinated.summary()
                } else if let ItemContent::Tool {
                    name,
                    input,
                    status,
                    ..
                } = &item.content
                {
                    // A call whose presentation is not formed yet, as
                    // one that just changed, is read here once.
                    match presented.titled(item) {
                        Some(title) => title.line(),
                        None => Title::of(name, input, *status).line(),
                    }
                } else if let Some(said) = presented.read_command(item) {
                    said.line()
                } else {
                    let (verb, label) = step_title(&item.content, None);
                    if verb.is_empty() {
                        label.into_owned()
                    } else {
                        format!("{verb} {label}")
                    }
                }),
                None => "1 step".to_owned(),
            },
            steps => summarize_steps(
                steps,
                items,
                presented,
                self.failed + self.denied > 0,
                self.denied >= steps.len(),
            )
            .unwrap_or_else(|| format!("{} steps", steps.len())),
        };
        self.summary.push_str(&self.state_suffix());
    }

    /// How the group stands, as the end of its summary line.
    pub(super) fn state_suffix(&self) -> Cow<'static, str> {
        // Still working outranks how the finished steps went, because a
        // reader deciding whether to wait needs that first. The row's mark
        // says it, beside the counting time, so the words do not.
        if self.running {
            return Cow::Borrowed("");
        }
        // Several steps say how many of them failed or were refused, after
        // the line that counted them: "Ran 3 commands · 1 failed", and
        // "all failed" where none went otherwise. How the group stands is
        // its row's mark, so its words say it only where the mark tells
        // something else: "Ran 2 commands · 1 failed · stopped", whose mark
        // is the partial failure's. A lone step's failure or refusal is its
        // mark's alone.
        let marked = self.glyph() == self.outcome.map(Status::from);
        let ending = match self.outcome {
            _ if marked => "",
            Some(ToolStatus::Stopped) => " · stopped",
            Some(ToolStatus::Ended) => " · ended",
            Some(ToolStatus::Waiting) => " · waiting on background work",
            Some(ToolStatus::Failed)
            | Some(ToolStatus::Denied)
            | Some(ToolStatus::Running)
            | Some(ToolStatus::Succeeded)
            | None => "",
        };
        let steps = self.work().count();
        if steps > 1 {
            let counted = |count: usize, word: &str| match count {
                0 => None,
                count if count >= steps => Some(format!("all {word}")),
                count => Some(format!("{count} {word}")),
            };
            let counts = [
                counted(self.failed, "failed"),
                counted(self.denied, "denied"),
            ];
            let counts: Vec<String> = counts.into_iter().flatten().collect();
            if !counts.is_empty() {
                return Cow::Owned(format!(" · {}{ending}", counts.join(", ")));
            }
        }
        Cow::Borrowed(ending)
    }

    /// Whether nothing has happened in this group since its prompt.
    ///
    /// A user message's remaining parts are what this is for: they arrive as
    /// separate items, and each one would otherwise open a group of its own.
    fn awaiting_activity(&self) -> bool {
        self.steps.is_empty() && self.prose.is_empty()
    }

    /// Extends the group's span to take in an item's stamp.
    ///
    /// The earliest start and latest observation the group actually has. Resumed
    /// history reaches the store unstamped, and a group that mixes it with live work should report
    /// the span it can account for rather than nothing at all.
    fn spans(&mut self, item: &Item) {
        self.since_card.takes_in(Span::of(item));
        self.span.takes_in(Span::of(item));
    }

    fn observe(&mut self, status: Option<ToolStatus>) {
        match status {
            Some(ToolStatus::Running) => self.running = true,
            Some(ToolStatus::Failed) => {
                self.failed += 1;
                self.outcome = Some(ToolStatus::Failed);
            }
            Some(status) => {
                if status == ToolStatus::Denied {
                    self.denied += 1;
                }
                if self.outcome != Some(ToolStatus::Failed) {
                    self.outcome = Some(status);
                }
            }
            None => {}
        }
    }
}

/// Consecutive reasoning with nothing to read, inside a group's steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Pause {
    /// How many of the group's steps came before it.
    pub(super) after: usize,
    /// The first thought's index into the snapshot's item list, which names
    /// the pause's row.
    pub(super) index: usize,
    /// How long the agent thought, from the first thought's start to the
    /// last one's latest observation.
    pub(super) millis: u64,
}

impl Pause {
    /// Shorter thinking is the ordinary gap between steps; it stays as
    /// hidden as the thoughts themselves.
    pub(super) const SHOWN_FROM_MS: u64 = 2_000;
}

/// A run of hidden thoughts being gathered into a [`Pause`].
#[derive(Debug, Clone, Copy)]
struct Thinking {
    lies: Lies,
    after: usize,
    index: usize,
    span: Span,
}

/// Where a run of hidden thoughts is listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lies {
    /// Among the steps of the group at this index.
    Among(usize),
    /// At the head of the strip of the work it led to, once the agent had
    /// handed control back.
    Ahead,
    /// Nowhere: it followed its group's prose, below the strip.
    Unlisted,
}

impl Thinking {
    fn pause(self) -> Option<Pause> {
        let millis = self.span.end?.saturating_sub(self.span.start?);
        (millis >= Pause::SHOWN_FROM_MS).then_some(Pause {
            after: self.after,
            index: self.index,
            millis,
        })
    }
}

/// When some work happened: its earliest start and latest observation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
struct Span {
    start: Option<u64>,
    end: Option<u64>,
}

impl Span {
    fn of(item: &Item) -> Self {
        Self {
            start: item.started_at.or(item.at),
            end: item.at,
        }
    }

    fn takes_in(&mut self, other: Span) {
        self.start = match (self.start, other.start) {
            (Some(own), Some(other)) => Some(own.min(other)),
            (own, other) => own.or(other),
        };
        self.end = self.end.max(other.end);
    }
}

/// Whether `item` is a succeeded file edit rendered directly as its canonical
/// edit diff card (`TurnPart::Edits` in the main transcript, or an inline edit
/// card in a subagent transcript) rather than duplicated inside a tool group.
pub(super) fn is_carded_edit(item: &Item) -> bool {
    matches!(
        &item.content,
        ItemContent::Changes {
            changes,
            status: ToolStatus::Succeeded,
        } if !changes.is_empty()
    )
}

/// Whether the agent is addressing the reader with this item.
///
/// The answer, not its narration and not its reasoning: those are part of the
/// work rather than a report on it. Their consecutive text chunks stay
/// together; a later tool starts a new chronological group.
fn speaks(item: &Item) -> bool {
    matches!(
        (item.role, &item.content),
        (
            Role::Assistant,
            ItemContent::Text {
                thinking: false,
                phase: Phase::Final,
                ..
            }
        )
    )
}

/// The title and outcome of a background command's notice, as the chat host
/// heads it: `Run the tests · failed (exit 2)`, or `Background command
/// finished` for a command it has no description of.
pub(super) fn command_outcome(heading: &str) -> Option<(&str, &str)> {
    let (title, outcome) = heading
        .strip_prefix("Background command ")
        .map(|outcome| ("Background command", outcome))
        .or_else(|| heading.rsplit_once(" · "))?;
    let known = matches!(outcome, "finished" | "stopped" | "failed")
        || outcome
            .strip_prefix("failed (exit ")
            .and_then(|code| code.strip_suffix(')'))
            .and_then(|code| code.parse::<i32>().ok())
            .is_some();
    known.then_some((title, outcome))
}

/// Whether `items[index]` is the notice that a background command ended
/// whose launch is among `open`'s steps, with a row that already shows the
/// same ending. The notice names the command by what was run, or by its
/// description when the chat host knew no more; the latest launch so named
/// is the one it is taken to settle.
///
/// While a turn goes on, Claude Code can tell of one command ending twice:
/// as it ends, and again as the news reaches the model. Drawn, the notice
/// then appeared twice between the steps it split apart.
fn settles_launch_in<T: Borrow<Item>>(open: &Turn, items: &[T], index: usize) -> bool {
    let ItemContent::Delivery {
        kind: chat::DeliveryKind::Notice,
        from,
        summary,
        body,
        ..
    } = &items[index].borrow().content
    else {
        return false;
    };
    let ran = body.trim();
    let Some((_, outcome)) = command_outcome(summary) else {
        return false;
    };
    if !from.is_empty() || ran.is_empty() {
        return false;
    }
    open.steps
        .iter()
        .rev()
        .find_map(|step| match &items[step.index].borrow().content {
            ItemContent::Command {
                action: chat::CommandAction::Run,
                command,
                label,
                status,
                exit_code,
                ..
            } if command.trim() == ran || label.trim() == ran => Some((*status, *exit_code)),
            _ => None,
        })
        .is_some_and(|(status, exit_code)| shows_outcome(outcome, status, exit_code))
}

/// Whether a command row with `status` and `exit_code` says what a notice's
/// `outcome` does. A row that ended some other way, or with no outcome, leaves
/// the notice as the only record of how the command ended.
fn shows_outcome(outcome: &str, status: ToolStatus, exit_code: Option<i32>) -> bool {
    match outcome {
        "finished" => status == ToolStatus::Succeeded,
        "stopped" => status == ToolStatus::Stopped,
        "failed" => status == ToolStatus::Failed,
        failed => {
            let code = failed
                .strip_prefix("failed (exit ")
                .and_then(|code| code.strip_suffix(')'))
                .and_then(|code| code.parse::<i32>().ok());
            status == ToolStatus::Failed && code.is_some() && code == exit_code
        }
    }
}

/// Whether a group is still taking steps, and if not, what closed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Open {
    /// Steps, narration and reasoning join the current group.
    Taking,
    /// The agent spoke to the reader. More speech joins the same group,
    /// because one answer reaches the transcript as several text items and a
    /// boundary between them would claim there was work in between; anything
    /// else starts a new group.
    Spoke,
    /// The reader was asked something, or nothing has started yet. Whatever
    /// comes next starts a new group.
    Closed,
}

/// Splits `items` into groups of work, preserving their order.
///
/// A user message opens a group, and so does the first activity after the
/// agent last handed control back. The group runs until the agent says
/// something to the reader or asks them something; tool calls, commands,
/// reasoning and narration join the group that is open. A tool after prose
/// opens another group, so the tool strip never jumps ahead of earlier text.
///
/// The item that closes a group is the last item *in* that group rather than
/// the first item of the next one, because that is the order the view draws:
/// what was asked, what was done, then what came of it. A group therefore
/// reads as one block of work and the sentence it produced.
///
/// `asked_after` holds the ids of items the reader was asked something after.
/// A question never enters the transcript and disappears the moment it is
/// answered, so the boundary it creates has to be remembered by the caller;
/// without that, answering a question would silently merge the work before it
/// with the work after.
///
/// Consecutive user messages with no activity between them share one group.
/// They have to, because a prompt carrying attachments arrives as one item per
/// content part and each part is a `Role::User` item; grouping them by arrival
/// would detach the agent's work from the message that caused it and print an
/// "attachment" bubble as though the reader had sent it alone. Two messages
/// the reader genuinely sent back to back land in one group as well, which is
/// right for the same reason: there is no activity between them to attribute.
///
/// `presented` reads what an item did to work with other agents, where a
/// message or a launch is drawn as a card among the prose rather than as a
/// step, and the titles that name a group of one tool call. It also says
/// where a message must not join the prompt before it, as when that prompt
/// failed and its notice, kept outside `items`, is drawn after its group.
///
/// An agent's report on the work a launch among `items` gave it is folded
/// into that launch, whose row is the agent's one row: it says how the agent
/// stands, opens its transcript and holds what it reported. Drawn apart, the
/// report listed every helper twice. Folded, it is no message that starts
/// other work either: what the agent goes on to do once it reads the report
/// opens a group of its own, as work after an answer does. A notice that
/// only says the agent ended goes with it, since the row says so. A report
/// whose launch is not among `items`, or that answers a later message to its
/// agent, keeps its row, as does a notice with something to say.
pub(super) fn group<'c, T: Borrow<Item>>(
    items: &[T],
    asked_after: &HashSet<String>,
    presented: impl Presented<'c>,
) -> Vec<Turn> {
    let coordinated = |item: &Item| presented.coordinated(item);
    // A notice kept outside `items` is drawn after its prompt's group, so a
    // later message joining that group would put the old notice below it.
    let follows_retained_notice = |turn: &Turn, incoming: &Item| {
        turn.prompt
            .iter()
            .rev()
            .map(|&index| items[index].borrow())
            .find(|prompt| !matches!(prompt.content, ItemContent::Delivery { .. }))
            .is_some_and(|typed| presented.separates(typed, incoming))
    };
    let mut turns: Vec<Turn> = Vec::new();
    let mut state = Open::Closed;
    let mut newest_running = None;
    // Reasoning that draws nothing still took time. While a group is taking
    // work, it counts toward that group; once the agent has handed control
    // back, by speaking or asking, toward the group the work it led to opens.
    let mut unplaced: Option<Span> = None;
    // The hidden thoughts since the last drawn item, and the group whose
    // steps they fall among; a drawn item ends the run.
    let mut thinking: Option<Thinking> = None;
    // The group a hidden thought at the very end was counted toward.
    let mut thinking_in = None;
    // Each listed agent a launch started, by the launch's index, until its
    // report comes back or a message gives it other work; and each whose
    // report has come back, until a message gives it other work.
    let mut launched: HashMap<&'c str, usize> = HashMap::new();
    let mut reported: HashSet<&'c str> = HashSet::new();
    let mut reports: HashMap<usize, usize> = HashMap::new();
    // The listed agent each launch started, by the launch's index.
    let mut rows: HashMap<usize, &'c str> = HashMap::new();
    for (index, item) in items.iter().map(Borrow::borrow).enumerate() {
        if let Some(agent) = presented
            .reported_by(item)
            .filter(|_| !asked_after.contains(item.id.as_str()))
        {
            let folds = match &item.content {
                ItemContent::Delivery {
                    kind: chat::DeliveryKind::Report,
                    ..
                } => launched.remove(agent).map(|launch| {
                    reports.insert(launch, index);
                    reported.insert(agent);
                }),
                // That the agent ended, with nothing to say, is what its
                // row already shows: either before its report, or after a
                // report it handed back itself.
                ItemContent::Delivery {
                    kind: chat::DeliveryKind::Notice,
                    body,
                    ..
                } if body.is_empty()
                    && (launched.contains_key(agent) || reported.contains(agent)) =>
                {
                    Some(())
                }
                _ => None,
            };
            if folds.is_some() {
                // Its agent's report is not what the agent says next: that
                // starts other work, as anything after an answer does.
                if state == Open::Spoke {
                    state = Open::Closed;
                }
                continue;
            }
        }
        if let Some(step) = coordinated(item) {
            if let Some(agent) = presented.launches(item) {
                launched.insert(agent, index);
                rows.insert(index, agent);
            } else if step.is_message() {
                for address in step.steps().iter().flat_map(|sent| &sent.reading.subagents) {
                    let agent = presented.listed(address).unwrap_or(address);
                    launched.remove(agent);
                    reported.remove(agent);
                }
            }
        }
        // A background command that ends while the agent works on, launched
        // among the steps of the group it lands in, says nothing that row
        // does not show by then, so it is neither drawn nor treated as a
        // message that starts other work. Once the agent has handed back,
        // the notice is what it resumed for, and opens that work as any
        // message does.
        if state == Open::Taking
            && !asked_after.contains(item.id.as_str())
            && turns
                .last()
                .is_some_and(|open| settles_launch_in(open, items, index))
        {
            continue;
        }
        // The plan card shows what the agent's plan now says, so its call
        // publishing the plan would only say "Updated the plan" again. A
        // question asked after it still ends the group, so that call stays.
        if presented.publishes_plan(item) && !asked_after.contains(item.id.as_str()) {
            continue;
        }
        thinking_in = None;
        if !renders(&item.content) {
            if matches!(item.content, ItemContent::Text { thinking: true, .. }) {
                let open = turns.len().checked_sub(1).filter(|_| state == Open::Taking);
                let (lies, after) = match open {
                    Some(at) => {
                        let turn = &mut turns[at];
                        turn.spans(item);
                        // Thinking after the group's prose fell below its
                        // strip, so the strip neither lists it nor counts on
                        // through it: the work it leads to opens below.
                        let lies = if turn.prose.is_empty() {
                            thinking_in = Some(at);
                            Lies::Among(at)
                        } else {
                            Lies::Unlisted
                        };
                        (lies, turn.steps.len())
                    }
                    None => {
                        unplaced.get_or_insert_default().takes_in(Span::of(item));
                        (Lies::Ahead, 0)
                    }
                };
                thinking
                    .get_or_insert(Thinking {
                        lies,
                        after,
                        index,
                        span: Span::default(),
                    })
                    .span
                    .takes_in(Span::of(item));
            }
            // A question asked after it still ends the group, though the
            // item draws nothing, and ends the thinking listed in it: the
            // reader's answer was not.
            if asked_after.contains(item.id.as_str()) {
                state = Open::Closed;
                if let Some(Thinking {
                    lies: Lies::Among(at),
                    ..
                }) = thinking
                {
                    turns[at].pauses.extend(thinking.and_then(Thinking::pause));
                }
                thinking = None;
                // The agent is waiting on the reader now, not thinking.
                thinking_in = None;
                // Nor is thinking before the question part of the work the
                // answer leads to: that work starts once the reader answers.
                unplaced = None;
            }
            continue;
        }
        let asked = asked_after.contains(item.id.as_str());
        // Thinking among a group's steps lies where it fell, whatever group
        // this item goes on to join.
        let ahead = thinking.take().and_then(|run| match run.lies {
            Lies::Among(at) => {
                turns[at].pauses.extend(run.pause());
                None
            }
            Lies::Ahead => run.pause(),
            Lies::Unlisted => None,
        });
        // A message from outside this stretch of work - the reader's own
        // prompt, a steering message, anything the harness delivers on their
        // behalf - is a new instruction, so the work that follows it is
        // attributed to it and not to whatever was running when it landed.
        if item.role == Role::User && !item.content.is_step() {
            // Thinking before the reader's next message was not work on it.
            unplaced = None;
            match turns.last_mut() {
                Some(turn)
                    if state == Open::Taking
                        && turn.awaiting_activity()
                        && !follows_retained_notice(turn, item) =>
                {
                    turn.prompt.push(index);
                    turn.spans(item);
                }
                _ => turns.push(Turn::opened(items, index, true)),
            }
            state = if asked { Open::Closed } else { Open::Taking };
            continue;
        }
        let speech = speaks(item);
        let slot = if coordinated(item).is_some_and(Coordinated::is_card) {
            Slot::Card
        } else {
            slot_of(item)
        };
        // Messages one after another fold into a group of their own, as the
        // steps between two stretches of prose do. The first was drawn as a
        // card until the second came, so it leaves the prose for that
        // group, which it names; one that opened its group becomes that
        // group. Anything drawn between them keeps them apart, so the
        // timeline stays in the order it happened.
        let message = slot == Slot::Card && coordinated(item).is_some_and(Coordinated::is_message);
        // Moves the message card drawn last into a run of messages of its
        // own, which the messages after it join.
        let fold_into_run = |turns: &mut Vec<Turn>| {
            let Some(turn) = turns.last_mut() else {
                return;
            };
            if !turn.prose.last().is_some_and(|placed| {
                placed.slot == Slot::Card
                    && coordinated(items[placed.index].borrow())
                        .is_some_and(Coordinated::is_message)
            }) {
                return;
            }
            let first = turn.prose.pop().expect("the message drawn last");
            let lone = turn.prompt.is_empty() && turn.steps.is_empty() && turn.prose.is_empty();
            if !lone {
                // The group's time ends where it did before the message;
                // the message, and what came after it, start the run's.
                let since = turn.since_card;
                turn.span = turn.before_card;
                turns.push(Turn::opened(items, first.index, false));
                turns.last_mut().expect("the run").span.takes_in(since);
            }
            let run = turns.last_mut().expect("a group is open");
            run.messages = true;
            run.steps.push(first);
            let sent = items[first.index].borrow();
            run.observe(
                sent.content
                    .status()
                    .zip(coordinated(sent))
                    .map(|(status, sent)| sent.status(status)),
            );
        };
        if message && state == Open::Taking {
            fold_into_run(&mut turns);
        }
        // A message joins the messages before it; anything else drawn as a
        // step after them is other work, with a group of its own.
        let joins_messages = turns
            .last()
            .is_some_and(|turn| turn.messages && turn.prose.is_empty())
            && state == Open::Taking;
        // Thoughts after the messages do not make a step one of them.
        let leaves_messages = slot == Slot::Step
            && state == Open::Taking
            && turns.last().is_some_and(|turn| {
                turn.messages
                    && turn
                        .prose
                        .iter()
                        .all(|placed| placed.slot == Slot::Thinking)
            });
        let joins_messages = message && joins_messages;
        // Each rendered group is prompt, contiguous tools, then prose. A tool
        // arriving after any visible prose must start another group; otherwise
        // the view would move it ahead of that earlier reasoning or narration.
        // Pictures are the exception: an image is what a step produced, such
        // as a screenshot it read, so the next step joins the same group and
        // its picture joins the same gallery, beneath the rows that made them.
        //
        // Reasoning the reader can read is part of the work, as hidden
        // reasoning is: a thought between two commands is listed among the
        // group's steps rather than drawn as prose that splits it, which is
        // what turned a long stretch of work into a column of one-step rows,
        // one per thought.
        let resumes_tools = slot == Slot::Step
            && turns.last().is_some_and(|turn| {
                turn.prose.iter().any(|placed| {
                    placed.slot != Slot::Thinking
                        && !matches!(
                            items[placed.index].borrow().content,
                            ItemContent::Image { .. }
                        )
                })
            });
        if state == Open::Closed
            || (state == Open::Spoke && !speech)
            || resumes_tools
            || leaves_messages
        {
            // The thoughts that led to this work, after what the agent said
            // last, open its group rather than trailing the words before.
            let led = match turns.last_mut() {
                Some(turn) if resumes_tools || leaves_messages => {
                    let from = turn
                        .prose
                        .iter()
                        .rposition(|placed| placed.slot != Slot::Thinking)
                        .map_or(0, |at| at + 1);
                    let led = turn.prose.split_off(from);
                    // Their time leaves with them.
                    if !led.is_empty() {
                        turn.span = turn.before_thoughts;
                    }
                    led
                }
                _ => Vec::new(),
            };
            let mut opened = Turn::opened(items, index, false);
            for placed in &led {
                opened.span.takes_in(Span::of(items[placed.index].borrow()));
            }
            opened.steps = led;
            turns.push(opened);
        }
        // `turns` is non-empty: the branch above pushes when it would be, and
        // the states that skip it only occur once a group exists.
        let at = turns.len() - 1;
        let turn = turns.last_mut().expect("a group is open");
        // Thinking once the agent had spoken counts toward the work it led
        // to, and so opens that work's strip.
        if slot == Slot::Step
            && turn.steps.is_empty()
            && let Some(pause) = ahead
        {
            turn.pauses.push(pause);
        }
        let status = item.content.status();
        match coordinated(item) {
            // A message among messages counts toward their group. Its row
            // says how it stands in words, as a card does, so it leaves the
            // activity indicator to running steps.
            Some(step) if joins_messages => {
                turn.observe(status.map(|status| step.status(status)));
            }
            // A card shows how it went itself; the strip summarizes only the
            // steps it collapses, so a refused message beside a lookup does
            // not mark the lookup failed. Still waiting on one keeps the
            // group working, which is counted once the cards have settled
            // where they are drawn.
            Some(_) if slot == Slot::Card => {}
            coordinated => {
                let status = match coordinated {
                    Some(step) => status.map(|status| step.status(status)),
                    None => status,
                };
                if slot == Slot::Step && status == Some(ToolStatus::Running) {
                    newest_running = Some(at);
                }
                turn.observe(status);
            }
        }
        let before = turn.span;
        turn.spans(item);
        let thought = unplaced.take();
        if let Some(thought) = thought {
            turn.span.takes_in(thought);
        }
        if slot == Slot::Card && !joins_messages {
            // A message drawn as a card may yet leave for a run of its own,
            // taking its time and the thinking that led to it.
            turn.before_card = before;
            turn.since_card = Span::of(item);
            turn.since_card.takes_in(thought.unwrap_or_default());
        }
        // Thoughts drawn after the group's steps, with nothing else after
        // them, came between those steps and this one.
        if slot == Slot::Step && !turn.messages {
            let from = turn
                .prose
                .iter()
                .rposition(|placed| placed.slot != Slot::Thinking)
                .map_or(0, |at| at + 1);
            if from < turn.prose.len()
                && turn.prose[..from].iter().all(|placed| {
                    matches!(
                        items[placed.index].borrow().content,
                        ItemContent::Image { .. }
                    )
                })
            {
                let led = turn.prose.split_off(from);
                turn.steps.extend(led);
            }
        }
        // A thought while the group is at work, with nothing drawn after its
        // steps, is listed among them.
        let among_steps = slot == Slot::Thinking
            && state == Open::Taking
            && !turn.messages
            && !turn.steps.is_empty()
            && turn.prose.is_empty();
        match slot {
            Slot::Thinking if among_steps => turn.steps.push(Placed { index, slot }),
            Slot::Step => turn.steps.push(Placed { index, slot }),
            Slot::Card if joins_messages => turn.steps.push(Placed { index, slot }),
            Slot::Thinking | Slot::Commentary | Slot::Prose | Slot::Card => {
                if slot == Slot::Thinking
                    && turn
                        .prose
                        .last()
                        .is_none_or(|placed| placed.slot != Slot::Thinking)
                {
                    turn.before_thoughts = before;
                }
                turn.prose.push(Placed { index, slot })
            }
        }
        // Several messages one command sent are a run of messages by
        // themselves, as the same messages sent one call at a time are.
        if message
            && !joins_messages
            && coordinated(item).is_some_and(|sent| sent.steps().len() > 1)
        {
            fold_into_run(&mut turns);
        }
        state = if asked {
            Open::Closed
        } else if speech {
            Open::Spoke
        } else {
            Open::Taking
        };
    }
    // A thought still being written as the newest item keeps the group it
    // is listed in at work.
    if presented.working()
        && let Some(turn) = turns.last_mut()
        && turn
            .steps
            .last()
            .is_some_and(|placed| placed.slot == Slot::Thinking && placed.index + 1 == items.len())
    {
        turn.running = true;
    }
    // Thinking that is still going on keeps its group's clock running,
    // though it draws nothing and its steps have finished.
    if presented.working()
        && let Some(turn) = thinking_in.and_then(|at| turns.get_mut(at))
    {
        turn.running = true;
        turn.thinking = true;
    }
    // Thinking at the end of a group that is still going on is what the
    // working indicator shows; once it is over, it closes the strip.
    if let Some(run) = thinking
        && let Lies::Among(at) = run.lies
        && !(presented.working() && thinking_in.is_some())
    {
        turns[at].pauses.extend(run.pause());
    }
    if !rows.is_empty() {
        for turn in &mut turns {
            for placed in turn.prose.iter().chain(&turn.steps) {
                if let Some(&agent) = rows.get(&placed.index) {
                    turn.helpers.push(agent.to_owned());
                }
                if let Some(&report) = reports.get(&placed.index) {
                    turn.reports.push((placed.index, report));
                }
            }
        }
    }
    for turn in &mut turns {
        // A card still waiting on its answer keeps its group working.
        turn.running |= turn.prose.iter().any(|placed| {
            placed.slot == Slot::Card
                && items[placed.index].borrow().content.status() == Some(ToolStatus::Running)
        });
        turn.describe(items, &presented);
    }
    if let Some(turn) = newest_running.and_then(|at| turns.get_mut(at)) {
        turn.newest_running = true;
    }
    turns
}

/// Streaming prose changes its body without changing placement or a group's
/// status/timing. Immutable unchanged items take a pointer comparison; changed
/// steps and timestamps conservatively request normal grouping.
pub(super) fn same_structure(
    previous: &[std::sync::Arc<Item>],
    next: &[std::sync::Arc<Item>],
) -> bool {
    previous.len() == next.len() && previous.iter().zip(next).all(|(old, new)| {
        std::sync::Arc::ptr_eq(old, new) || (
            old.id == new.id && old.role == new.role && old.at == new.at && old.started_at == new.started_at
            && (matches!((&old.content, &new.content),
                (ItemContent::Text { thinking: a, phase: ap, .. }, ItemContent::Text { thinking: b, phase: bp, .. })
                if a == b && ap == bp && renders(&old.content) == renders(&new.content))
                || old.content == new.content))
    })
}

/// Whether an item would put anything on screen.
///
/// A provider that announces a session emits a notice with no body, and the
/// surface used to draw it as an empty rectangle at the top of every
/// conversation - two of them, in fact, one captioned and one blank. A text
/// answer with nothing in it is also the transient state of a message that is
/// about to stream. Reasoning with nothing to read, which is most of what
/// Claude sends, is working time rather than a row: grouping counts its
/// time without placing it.
pub(super) fn renders(content: &ItemContent) -> bool {
    match content {
        ItemContent::Text { thinking: true, .. } => !super::reasoning::contentless(content),
        ItemContent::Text { text, .. } => !text.trim().is_empty(),
        _ => true,
    }
}

/// What grouping reads from items' presentations: what an item did to work
/// with other agents, and what a plain tool call's row says it did. Both
/// are formed once per change to an item and kept with its presentation.
///
/// A closure over coordination alone is one, with no titles kept: a group
/// that is a single tool call then reads that call's input to name itself.
pub(super) trait Presented<'c> {
    fn coordinated(&self, item: &Item) -> Option<&'c Coordinated>;
    fn titled(&self, _item: &Item) -> Option<&'c Title> {
        None
    }
    /// What a shell command did, read once per change to it.
    fn reading(&self, _item: &Item) -> Option<&'c Reading> {
        None
    }
    /// A shell command's line, read from its kept reading or, before one
    /// is formed, from the command itself.
    fn read_command(&self, item: &Item) -> Option<Said> {
        let ItemContent::Command {
            action: chat::CommandAction::Run,
            command,
            status,
            ..
        } = &item.content
        else {
            return None;
        };
        let said =
            |reading: &Reading| command_said(reading, *status, &|path| path.to_owned(), None);
        Some(match self.reading(item) {
            Some(reading) => said(reading),
            None => said(&command_reading::read(command)),
        })
    }
    /// Whether `incoming` opens a group of its own rather than joining the
    /// prompt whose latest typed message is `typed`, which has no activity
    /// yet. Parts of one message still share their prompt.
    fn separates(&self, _typed: &Item, _incoming: &Item) -> bool {
        false
    }
    /// Whether the agent is still at work on the newest of these items, so a
    /// thought with nothing to read at the end is thinking still going on.
    fn working(&self) -> bool {
        false
    }
    /// The agent `item` launched, by the ID its conversation lists it under,
    /// when it is a launch drawn as one agent's row: the row a report from
    /// that agent folds into.
    fn launches(&self, item: &Item) -> Option<&'c str> {
        let step = self.coordinated(item)?.only()?;
        if !step.is_card() || step.reading.cli {
            return None;
        }
        match (&step.reading.kind, step.reading.subagents.as_slice()) {
            (chat::coordination::Kind::Spawn(_), [agent]) => Some(agent.as_str()),
            _ => None,
        }
    }
    /// The ID its conversation lists the agent a provider addresses as
    /// `address` under, where that is another.
    fn listed(&self, _address: &str) -> Option<&'c str> {
        None
    }
    /// The listed agent whose report on its work, or notice that it ended,
    /// `item` delivers, by the ID its conversation lists it under.
    fn reported_by(&self, _item: &Item) -> Option<&'c str> {
        None
    }
    /// Whether `item` is the agent publishing its plan, which the pinned
    /// plan card above the transcript already shows, so it draws no row.
    fn publishes_plan(&self, _item: &Item) -> bool {
        false
    }
    /// The conversation's folder, which paths an edit names relative to it
    /// are read against: see [`edited_file`].
    fn directory(&self) -> Option<&'c std::path::Path> {
        None
    }
}

impl<'c, F: Fn(&Item) -> Option<&'c Coordinated>> Presented<'c> for F {
    fn coordinated(&self, item: &Item) -> Option<&'c Coordinated> {
        self(item)
    }
}

/// Where an item belongs inside its group.
///
/// A session notice is filed with the agent's own narration: it is the
/// harness saying something about the session rather than the agent
/// addressing the reader, so it takes the one recessed line that treatment
/// draws instead of being typeset like an answer. It used to be dropped from
/// the transcript entirely and the newest one pinned above it as a heading,
/// which read as the conversation's subtitle and cost a row on every frame.
pub(super) fn slot_of(item: &Item) -> Slot {
    if item.role == Role::System {
        return Slot::Commentary;
    }
    match &item.content {
        ItemContent::Text { thinking: true, .. } => Slot::Thinking,
        ItemContent::Text {
            phase: Phase::Commentary,
            ..
        } => Slot::Commentary,
        content if content.is_step() => Slot::Step,
        _ => Slot::Prose,
    }
}

/// The one-line summary a collapsed step shows.
///
/// This is the difference between a transcript that says `read · Completed` and
/// one that says `Read src/app.rs`. The provider's own label wins when it has
/// one, because the provider knows what it was doing; the fallbacks exist so an
/// adapter that cannot supply a label still produces something a reader can act
/// on rather than the word "Tool".
pub(super) fn step_label(content: &ItemContent) -> Cow<'_, str> {
    Cow::Borrowed(match content {
        ItemContent::Text { .. } => "Thinking",
        ItemContent::Command {
            label,
            command,
            action,
            ..
        } => {
            if *action == chat::CommandAction::Run {
                // What ran is the command. A provider's description of it
                // ("Run tests for module 295") reads as a second verb after
                // "Ran", and it is not what a reader scanning for the command
                // that failed is looking for; the open step shows it.
                first_line(if command.trim().is_empty() {
                    label
                } else {
                    command
                })
            } else if label.is_empty() {
                first_line(command)
            } else if label == command {
                // Built-in reads/searches carry the exact target in both
                // fields. A filename or pattern may itself start with a verb.
                label
            } else {
                target(*action, label)
            }
        }
        ItemContent::Changes { changes, status } => match changes.as_slice() {
            // An edit whose input is still arriving: what it changes, and so
            // whether it adds or edits a file, is not known yet.
            [] if *status == ToolStatus::Running => "Preparing an edit",
            // One that ended without describing its change still edited,
            // or tried to edit, something.
            [] => "a file",
            [single] => single.path.as_str(),
            changes => return Cow::Owned(format!("{} files", changes.len())),
        },
        ItemContent::WebSearch { query, .. } => query.as_str(),
        // Its input is not read here: a row's title is formed once, with
        // its presentation (see `step_title`).
        ItemContent::Tool { name, .. } => return Cow::Owned(Title::unread(name).label),
        ItemContent::Image { description, .. } => description.as_str(),
        // As `chat::delivery_heading` has it, less a named sender's summary.
        ItemContent::Delivery { from, summary, .. } => {
            if !from.is_empty() {
                from.as_str()
            } else if !summary.is_empty() {
                summary.as_str()
            } else {
                // Its address is the provider's, not a name the reader knows.
                "Another agent"
            }
        }
    })
}

/// What a provider said a shell command was for, when it said something the
/// command does not already say. The row names the command, so this is the
/// secondary line its detail and accessible name carry.
pub(super) fn command_description(content: &ItemContent) -> Option<&str> {
    match content {
        ItemContent::Command {
            label,
            command,
            action: chat::CommandAction::Run,
            ..
        } => {
            let label = label.trim();
            (!label.is_empty() && !command.trim().is_empty() && label != command.trim())
                .then_some(label)
        }
        _ => None,
    }
}

/// A description the closed row keeps beside a command whose first line is
/// not the whole of it: a heredoc, a script, or a continued line.
#[cfg(test)]
pub(super) fn script_description(content: &ItemContent) -> Option<&str> {
    let ItemContent::Command { command, .. } = content else {
        return None;
    };
    command_description(content).filter(|_| command.trim().contains('\n'))
}

/// A command's label without the verb transcripts once stored in it.
///
/// Adapters used to write `Read src/app.rs` and `Search TODO`, which the verb
/// in front of every step turned into "Read Read src/app.rs". They write the
/// target alone now, and a transcript stored before that still holds the old
/// form, so the word is taken off here. Exact command targets are preserved
/// before this fallback; a distinct summary still lacks metadata to distinguish
/// a verb from a target name.
fn target(action: chat::CommandAction, label: &str) -> &str {
    let stored = match action {
        chat::CommandAction::Read => "Read ",
        chat::CommandAction::Search => "Search ",
        chat::CommandAction::List => "List ",
        chat::CommandAction::Run => return label,
    };
    match label.strip_prefix(stored) {
        Some(target) if !target.is_empty() => target,
        _ => label,
    }
}

/// A step's verb and label together. A plain tool call's are its `title`,
/// formed once from its input when the call changed; nothing here reads the
/// input, so a row drawn before its title is formed names its tool alone.
pub(super) fn step_title<'a>(
    content: &'a ItemContent,
    title: Option<&'a Title>,
) -> (&'static str, Cow<'a, str>) {
    match (content, title) {
        (ItemContent::Tool { .. }, Some(title)) => (title.verb, Cow::Borrowed(&title.label)),
        (content, _) => (step_verb(content), step_label(content)),
    }
}

/// What a shell command's row says it did: read a file, searched, listed a
/// directory, or ran something, rather than the script that did it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Said {
    pub(super) verb: &'static str,
    pub(super) label: String,
    /// Whether the label is the path of the one file the command read,
    /// which a row shows by its last components.
    pub(super) path: bool,
}

impl Said {
    pub(super) fn line(&self) -> String {
        format!("{} {}", self.verb, self.label)
    }
}

/// How a row tells a shell command, from its reading: `shown` names a path
/// the command wrote, as the row places it.
///
/// `moved` is where a leading `cd` went, as the row names it, when that is
/// not where the command would have run anyway: a command, or a search or
/// listing that names no path, says it ran there.
pub(super) fn command_said(
    reading: &Reading,
    status: ToolStatus,
    shown: &dyn Fn(&str) -> String,
    moved: Option<&str>,
) -> Said {
    use command_reading::Kind;
    let said = |verb: &'static str, label: String, path: bool| Said { verb, label, path };
    let here = |path: &Option<String>| {
        path.as_deref()
            .is_none_or(|path| matches!(path, "." | "./"))
    };
    let ran = |verb: &'static str| {
        let mut label = first_line(&reading.shown).to_owned();
        if let Some(moved) = moved {
            label.push_str(&format!(" in {moved}"));
        }
        said(verb, label, false)
    };
    match &reading.kind {
        // A refused command never ran; one that failed or was stopped did,
        // and its exit code says how it ended.
        Kind::Run if status == ToolStatus::Denied => ran("Tried to run"),
        Kind::Run => ran(verb("Running", "Ran", "Ran").said(status)),
        Kind::Read(files) => {
            let read = verb("Reading", "Read", "Tried to read").said(status);
            match files.as_slice() {
                [file] => said(read, shown(file), true),
                files => said(
                    read,
                    files
                        .iter()
                        .map(|file| file_name(file))
                        .collect::<Vec<_>>()
                        .join(", "),
                    false,
                ),
            }
        }
        Kind::Search { query, path } => {
            let searched = verb("Searching", "Searched", "Tried to search").said(status);
            let mut label = format!("for {query}");
            let place = if here(path) {
                moved.map(str::to_owned)
            } else {
                path.as_deref().map(shown)
            };
            if let Some(place) = place {
                label.push_str(&format!(" in {place}"));
            }
            said(searched, label, false)
        }
        Kind::List(path) => {
            let listed = verb("Listing", "Listed", "Tried to list").said(status);
            let place = if here(path) {
                moved.map(str::to_owned)
            } else {
                path.as_deref().map(shown)
            };
            said(listed, place.unwrap_or_else(|| "files".to_owned()), false)
        }
    }
}

/// A path's last component, which is how a row naming several files tells
/// them apart.
fn file_name(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    path.rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(path)
}

/// Whether a step's label is the path of the one file it acted on, which a
/// row shows by its last components; see [`super::disclosure::Headline`].
pub(super) fn names_path(content: &ItemContent, title: Option<&Title>) -> bool {
    match content {
        ItemContent::Changes { changes, .. } => changes.len() == 1,
        // A read or directory listing is labelled with the path it acted on,
        // whether that is also the command (a built-in read), beside a shell
        // command (Codex), or stored as "Read <file>"; one with no label shows
        // its command.
        ItemContent::Command {
            action: chat::CommandAction::Read | chat::CommandAction::List,
            label,
            ..
        } => !label.is_empty(),
        ItemContent::Tool { .. } => title.is_some_and(|title| title.path),
        _ => false,
    }
}

/// The file an edit's `path` names, as one key whether it is named
/// relative to `directory`, the conversation's folder, or in full within
/// it: relative to the folder there, and as written elsewhere, without `.`
/// or repeated separators. A `..` is kept, as the host keeps it, since a
/// link before it decides where it leads. A path already in that form, as
/// most are, is borrowed.
pub(super) fn edited_file<'a>(path: &'a str, directory: &std::path::Path) -> Cow<'a, str> {
    use std::path::{Component, Path};
    let named = Path::new(path);
    let within = named
        .is_absolute()
        .then(|| named.strip_prefix(directory).ok())
        .flatten()
        .unwrap_or(named);
    let parts = || {
        within
            .components()
            .filter(|part| !matches!(part, Component::CurDir | Component::RootDir))
    };
    // A path is its own key where its text is just its parts, one
    // separator apart.
    let text = within.to_str().unwrap_or(path);
    let written = text.strip_prefix('/').unwrap_or(text);
    if written
        .split('/')
        .eq(parts().map(|part| part.as_os_str().to_str().unwrap_or_default()))
    {
        return Cow::Borrowed(text);
    }
    let mut key = String::with_capacity(text.len());
    if within.has_root() {
        key.push('/');
    }
    for (index, part) in parts().enumerate() {
        if index > 0 {
            key.push('/');
        }
        key.push_str(&part.as_os_str().to_string_lossy());
    }
    Cow::Owned(key)
}

/// A path as a step row shows it: relative to the working directory when it
/// is inside it, as the agent itself would name it, and otherwise from the
/// home directory or the root, so it still reads as lying outside.
///
/// An absolute path is read as written, without resolving links, but with
/// `.`, `..` and repeated separators taken out, so `/work/../etc/x` is not
/// shown as though it lay in `/work`.
pub(super) fn shown_path<'a>(path: &'a str, working_directory: &std::path::Path) -> Cow<'a, str> {
    if !path.starts_with('/') {
        return Cow::Borrowed(path);
    }
    let path = lexical(std::path::Path::new(path));
    let root = lexical(working_directory);
    // Relative to the root itself, every path would lose the slash that
    // says where it lies.
    let inside = root.parent().is_some() && working_directory.is_absolute();
    match path.strip_prefix(&root) {
        Ok(relative) if inside && !relative.as_os_str().is_empty() => {
            Cow::Owned(relative.to_string_lossy().into_owned())
        }
        _ => Cow::Owned(crate::app::display_path(&path).into_owned()),
    }
}

/// `command` with `directory/` taken off the paths it writes in full, where
/// a path starts: at the start, after a space or a quote, or after `=`, so
/// `/mnt/backup/home/me/repo/x` keeps its whole path. `None` when it names
/// no path there.
pub(super) fn relative_command(command: &str, directory: &std::path::Path) -> Option<String> {
    let prefix = directory.to_str().filter(|prefix| prefix.len() > 1)?;
    let prefix = format!("{}/", prefix.trim_end_matches('/'));
    let mut shown = String::with_capacity(command.len());
    let mut rest = command;
    let mut changed = false;
    while let Some(at) = rest.find(&prefix) {
        let (before, after) = rest.split_at(at);
        shown.push_str(before);
        let path = &after[prefix.len()..];
        let starts = shown.chars().next_back().is_none_or(|before| {
            before.is_whitespace() || matches!(before, '\'' | '"' | '=' | '(')
        });
        // What follows is a path in the directory, not the directory itself
        // or the quote that closes it.
        let names = path
            .chars()
            .next()
            .is_some_and(|next| !next.is_whitespace() && !matches!(next, '\'' | '"'));
        if starts && names {
            changed = true;
        } else {
            shown.push_str(&prefix);
        }
        rest = path;
    }
    shown.push_str(rest);
    changed.then_some(shown)
}

/// Where a command ran, as its caption shows it, or `None` when it ran in the
/// conversation's own directory, where commands run unless they say
/// otherwise. Naming that directory on every command would repeat one long
/// path down the whole conversation.
pub(super) fn command_directory<'a>(
    working_directory: &'a str,
    conversation_directory: &std::path::Path,
) -> Option<Cow<'a, str>> {
    (!working_directory.is_empty()
        && lexical(std::path::Path::new(working_directory)) != lexical(conversation_directory))
    .then(|| shown_path(working_directory, conversation_directory))
}

/// The caption over an expanded command: where it ran, when that is
/// somewhere else (see [`command_directory`]), and otherwise what it is.
pub(super) fn command_caption<'a>(
    working_directory: &'a str,
    conversation_directory: &std::path::Path,
) -> Cow<'a, str> {
    command_directory(working_directory, conversation_directory).unwrap_or(Cow::Borrowed("Command"))
}

/// `path` with `.`, `..` and repeated separators taken out, as written.
fn lexical(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut normal = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normal.pop() {
                    normal.push(component);
                }
            }
            component => normal.push(component),
        }
    }
    normal
}

/// The verb a step is introduced with, kept separate from its target so the two
/// can be typeset differently.
pub(super) fn step_verb(content: &ItemContent) -> &'static str {
    match content {
        ItemContent::Text { .. } => "",
        // A step says what it is doing while it runs, and what it tried
        // when it did not happen; its status says why.
        ItemContent::Command { action, status, .. } => match action {
            chat::CommandAction::Read => verb("Reading", "Read", "Tried to read"),
            chat::CommandAction::Search => verb("Searching", "Searched", "Tried to search"),
            chat::CommandAction::List => verb("Listing", "Listed", "Tried to list"),
            // A command that failed or was stopped did run, and its exit
            // code says how it ended; only a refused one never ran.
            chat::CommandAction::Run if *status == ToolStatus::Denied => {
                return "Tried to run";
            }
            chat::CommandAction::Run => verb("Running", "Ran", "Ran"),
        }
        .said(*status),
        ItemContent::Changes { changes, status } => match changes.as_slice() {
            // An edit whose input is still arriving names no verb yet.
            [] if *status == ToolStatus::Running => return "",
            [single] => match single.kind {
                chat::ChangeKind::Added => verb("Adding", "Added", "Tried to add"),
                chat::ChangeKind::Deleted => verb("Deleting", "Deleted", "Tried to delete"),
                chat::ChangeKind::Updated => verb("Editing", "Edited", "Tried to edit"),
                chat::ChangeKind::Renamed { .. } => verb("Renaming", "Renamed", "Tried to rename"),
            },
            _ => verb("Editing", "Edited", "Tried to edit"),
        }
        .said(*status),
        // A search reported before its query, as Codex can, says only that
        // it searched rather than leaving "for" without what followed it.
        ItemContent::WebSearch { query, .. } if query.trim().is_empty() => "Searched the web",
        ItemContent::WebSearch { .. } => "Searched the web for",
        ItemContent::Tool { .. } => "",
        ItemContent::Image { .. } => "Viewed",
        ItemContent::Delivery { from, summary, .. } if from.is_empty() && !summary.is_empty() => "",
        ItemContent::Delivery { kind, .. } => kind.verb(),
    }
}

/// What a group did, told by kind and count the way a reader would tell
/// someone: "Edited 2 files, ran 3 commands, read a file". What changed comes
/// first because it is what a reader scrolling back is looking for; a kind
/// that did not happen is left out. `None` when nothing in the group is a
/// kind this can name, which is when a bare count is the honest summary.
fn summarize_steps<'c, T: Borrow<Item>>(
    steps: &[Placed],
    items: &[T],
    presented: &impl Presented<'c>,
    counts_steps: bool,
    // Every step was refused, so none of them happened: the line says what
    // they tried, "Tried to run 2 commands", and its end says why.
    tried: bool,
) -> Option<String> {
    let said = |done: &'static str, tried_to: &'static str| if tried { tried_to } else { done };
    let mut edited = std::collections::BTreeSet::new();
    // Edits are named by the files they changed, which is not how many
    // edits there were: a failed edit retried on the same file is two.
    let mut edits = 0;
    let (mut ran, mut read, mut searched, mut listed, mut web, mut used, mut viewed) =
        (0, 0, 0, 0, 0, 0, 0);
    // An edit whose input is still arriving names no file yet, and a
    // summary that left it out would hide a step that is still working.
    let mut preparing = 0;
    let mut coordinating = 0;
    // A skill is read, and context is added, rather than a tool used.
    let (mut skills, mut context) = (0, 0);
    for placed in steps {
        let item = items.get(placed.index)?.borrow();
        if let Some(coordinated) = presented.coordinated(item)
            && coordinated.involves_agents()
        {
            // A command that coordinated several times counts each.
            coordinating += coordinated
                .steps()
                .iter()
                .filter(|step| step.reading.involves_agents())
                .count();
            continue;
        }
        match &item.content {
            ItemContent::Changes { changes, status }
                if changes.is_empty() && *status == ToolStatus::Running =>
            {
                preparing += 1
            }
            ItemContent::Changes { changes, .. } => {
                edits += 1;
                edited.extend(changes.iter().map(|change| match presented.directory() {
                    Some(directory) => edited_file(&change.path, directory),
                    None => Cow::Borrowed(change.path.as_str()),
                }));
            }
            ItemContent::Command {
                action: chat::CommandAction::Run,
                command,
                ..
            } => {
                let formed;
                let reading = match presented.reading(item) {
                    Some(reading) => reading,
                    None => {
                        formed = command_reading::read(command);
                        &formed
                    }
                };
                match &reading.kind {
                    command_reading::Kind::Run => ran += 1,
                    command_reading::Kind::Read(files) => read += files.len(),
                    command_reading::Kind::Search { .. } => searched += 1,
                    command_reading::Kind::List(_) => listed += 1,
                }
            }
            ItemContent::Command { action, .. } => match action {
                chat::CommandAction::Run => ran += 1,
                chat::CommandAction::Read => read += 1,
                chat::CommandAction::Search => searched += 1,
                chat::CommandAction::List => listed += 1,
            },
            ItemContent::WebSearch { .. } => web += 1,
            ItemContent::Tool { name, .. } => match name.as_str() {
                "Skill" => skills += 1,
                "Claude context" | "Hook context" => context += 1,
                _ => used += 1,
            },
            ItemContent::Image { .. } => viewed += 1,
            ItemContent::Text { .. } | ItemContent::Delivery { .. } => {}
        }
    }
    let counted = |count: usize, one: &str, many: &str| match count {
        1 => format!("a {one}"),
        count => format!("{count} {many}"),
    };
    let mut parts = Vec::new();
    // Where the line goes on to count failed or refused steps, it counts
    // edits too, so "1 failed" is one of the edits it names and not one of
    // the files: "Made 2 edits to a file · 1 failed".
    if counts_steps && edits != edited.len() {
        let edits = match edits {
            1 => "an edit".to_owned(),
            edits => format!("{edits} edits"),
        };
        // An edit that named no file says only that it was made.
        let made = said("made", "make");
        parts.push(if edited.is_empty() {
            format!("{made} {edits}")
        } else {
            format!(
                "{made} {edits} to {}",
                counted(edited.len(), "file", "files")
            )
        });
    } else if !edited.is_empty() {
        parts.push(format!(
            "{} {}",
            said("edited", "edit"),
            counted(edited.len(), "file", "files")
        ));
    }
    if preparing > 0 {
        parts.push(match preparing {
            1 => "preparing an edit".to_owned(),
            count => format!("preparing {count} edits"),
        });
    }
    if ran > 0 {
        parts.push(format!(
            "{} {}",
            said("ran", "run"),
            counted(ran, "command", "commands")
        ));
    }
    match (read, skills) {
        (0, 0) => {}
        (read, 0) => parts.push(format!("read {}", counted(read, "file", "files"))),
        (0, skills) => parts.push(format!("read {}", counted(skills, "skill", "skills"))),
        (read, skills) => parts.push(format!(
            "read {} and {}",
            counted(read, "file", "files"),
            counted(skills, "skill", "skills")
        )),
    }
    if searched > 0 {
        let word = said("searched", "search");
        parts.push(match searched {
            1 => word.to_owned(),
            count => format!("{word} {count} times"),
        });
    }
    if listed > 0 {
        parts.push(format!(
            "{} {}",
            said("listed", "list"),
            counted(listed, "directory", "directories")
        ));
    }
    if web > 0 {
        let searched = said("searched", "search");
        parts.push(match web {
            1 => format!("{searched} the web"),
            count => format!("{searched} the web {count} times"),
        });
    }
    if used > 0 {
        parts.push(format!(
            "{} {}",
            said("used", "use"),
            counted(used, "tool", "tools")
        ));
    }
    if viewed > 0 {
        parts.push(format!(
            "{} {}",
            said("viewed", "view"),
            counted(viewed, "image", "images")
        ));
    }
    if context > 0 {
        let added = said("added", "add");
        parts.push(match context {
            1 => format!("{added} context"),
            count => format!("{added} context {count} times"),
        });
    }
    if coordinating > 0 {
        let worked = said("worked", "work");
        parts.push(match coordinating {
            1 => format!("{worked} with another agent"),
            count => format!("{worked} with other agents {count} times"),
        });
    }
    let mut summary = parts.join(", ");
    if tried {
        summary.insert_str(0, "tried to ");
    }
    let first = summary.get(..1)?.to_uppercase();
    summary.replace_range(..1, &first);
    Some(summary)
}

/// A command's first line, which is what a label should show when a provider
/// offered none. A heredoc or a multi-line pipeline would otherwise push the
/// whole script into a one-line summary.
pub(super) fn first_line(command: &str) -> &str {
    first_line_of(command)
}

/// The longest summary a group of one step keeps. The strip draws it on one
/// line and cuts it to the pane; this only bounds the text shaped for that,
/// as a one-line script can run to thousands of characters.
const SUMMARY_LIMIT: usize = 240;

/// A single step's summary, on one line and bounded for the strip.
/// The fade handles visual overflow; no ellipsis is injected into the text.
/// Full command text remains available in the open step.
pub(super) fn headline(summary: String) -> String {
    let line = first_line_of(&summary);
    if line.len() == summary.len() && line.chars().count() <= SUMMARY_LIMIT {
        return summary;
    }
    line.chars().take(SUMMARY_LIMIT).collect()
}

fn first_line_of(command: &str) -> &str {
    let line = command.trim();
    match line.find('\n') {
        Some(end) => line[..end].trim_end(),
        None => line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ChangeKind, CommandAction, FileChange};

    #[test]
    fn a_file_named_in_full_within_the_folder_is_the_file_named_relative_to_it() {
        let folder = std::path::Path::new("/work/project");
        let key = |path| edited_file(path, folder);
        assert!(matches!(key("src/lib.rs"), Cow::Borrowed("src/lib.rs")));
        assert_eq!(key("/work/project/src/lib.rs"), "src/lib.rs");
        assert!(matches!(key("/work/project/src/lib.rs"), Cow::Borrowed(_)));
        assert_eq!(key("./src//lib.rs"), "src/lib.rs");
        assert_eq!(key("/work/project/./src/lib.rs"), "src/lib.rs");
        assert!(matches!(key("/etc/hosts"), Cow::Borrowed("/etc/hosts")));
        assert_eq!(key("/etc//hosts"), "/etc/hosts");
        // A `..` is kept: a link before it decides where it leads.
        assert_eq!(key("../shared/lib.rs"), "../shared/lib.rs");
        assert_eq!(key("/work/project/../shared/lib.rs"), "../shared/lib.rs");
        assert_eq!(key("/work/projects/lib.rs"), "/work/projects/lib.rs");
    }

    fn text(id: &str, role: Role, phase: Phase, thinking: bool) -> Item {
        Item {
            id: id.into(),
            role,
            content: ItemContent::Text {
                text: "body".into(),
                thinking,
                phase,
            },
            started_at: None,
            at: None,
        }
    }

    fn command(id: &str, status: ToolStatus) -> Item {
        Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Command {
                label: String::new(),
                command: "cargo check".into(),
                working_directory: "/tmp".into(),
                action: CommandAction::Run,
                status,
                exit_code: None,
                duration_ms: None,
                output: String::new(),
            },
            started_at: None,
            at: None,
        }
    }

    fn stamped(item: Item, at: u64) -> Item {
        Item {
            started_at: None,
            at: Some(at),
            ..item
        }
    }

    fn slots(turn: &Turn) -> Vec<(usize, Slot)> {
        turn.prose.iter().map(|p| (p.index, p.slot)).collect()
    }

    fn steps(turn: &Turn) -> Vec<usize> {
        turn.steps.iter().map(|p| p.index).collect()
    }

    /// Nothing here coordinates with other agents.
    fn plain(_: &Item) -> Option<&'static Coordinated> {
        None
    }

    /// No question was pending, which is the ordinary case.
    fn unasked() -> HashSet<String> {
        HashSet::new()
    }

    /// A subagent's report prompts the work that follows it the way the
    /// reader's own message does, so that work is attributed to it rather
    /// than to whatever ran before it landed.
    #[test]
    fn prose_appends_reuse_structure_but_placement_and_status_changes_do_not() {
        use std::sync::Arc;
        let initial = vec![Arc::new(text(
            "answer",
            Role::Assistant,
            Phase::Final,
            false,
        ))];
        let mut appended = initial[0].as_ref().clone();
        let ItemContent::Text { text, .. } = &mut appended.content else {
            unreachable!()
        };
        text.push_str(" continued words");
        assert!(same_structure(&initial, &[Arc::new(appended.clone())]));
        appended.at = Some(42);
        assert!(!same_structure(&initial, &[Arc::new(appended.clone())]));
        appended.at = initial[0].at;
        let ItemContent::Text { thinking, .. } = &mut appended.content else {
            unreachable!()
        };
        *thinking = true;
        assert!(!same_structure(&initial, &[Arc::new(appended.clone())]));
        let ItemContent::Text { text, thinking, .. } = &mut appended.content else {
            unreachable!()
        };
        *thinking = false;
        text.clear();
        assert!(!same_structure(&initial, &[Arc::new(appended)]));
        let running = vec![Arc::new(command("step", ToolStatus::Running))];
        let resolved = vec![Arc::new(command("step", ToolStatus::Succeeded))];
        assert!(!same_structure(&running, &resolved));
        assert!(same_structure(&running, &running));
    }

    /// A command started in the background, described as `label`.
    fn launched(id: &str, ran: &str, described: &str, status: ToolStatus) -> Item {
        let mut item = command(id, status);
        let ItemContent::Command { command, label, .. } = &mut item.content else {
            unreachable!()
        };
        *command = ran.into();
        *label = described.into();
        item
    }

    /// A command row that ended with `code`.
    fn exited(mut item: Item, code: i32) -> Item {
        let ItemContent::Command { exit_code, .. } = &mut item.content else {
            unreachable!()
        };
        *exit_code = Some(code);
        item
    }

    /// The chat host's notice that a background command ended.
    fn ended(id: &str, summary: &str, body: &str) -> Item {
        Item {
            id: id.into(),
            role: Role::User,
            content: ItemContent::Delivery {
                kind: chat::DeliveryKind::Notice,
                from: String::new(),
                sender: "b1".into(),
                summary: summary.into(),
                body: body.into(),
            },
            started_at: None,
            at: None,
        }
    }

    /// The reported transcript: two commands, one of them in the background,
    /// its notice twice, four more commands and the answer. The notices
    /// split one stretch of work into "Ran 2 commands", two rows repeating
    /// the background command's description, and "Ran 4 commands".
    #[test]
    fn a_background_commands_notice_during_work_leaves_its_group_whole() {
        let tests = "cargo test -p device --test load --test inspector";
        let described = "Run device load and inspector tests";
        let heading = format!("{described} · finished");
        let mut items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("c1", ToolStatus::Succeeded),
            launched("bg", tests, described, ToolStatus::Succeeded),
            ended("live-notice", &heading, tests),
            ended("recorded-notice", &heading, tests),
        ];
        for at in 0..4 {
            items.push(command(&format!("more{at}"), ToolStatus::Succeeded));
        }
        items.push(text("a1", Role::Assistant, Phase::Final, false));
        let turns = group(&items, &unasked(), plain);
        assert_eq!(turns.len(), 1, "{turns:#?}");
        assert_eq!(turns[0].prompt, [0]);
        assert_eq!(steps(&turns[0]), [1, 2, 5, 6, 7, 8]);
        assert_eq!(slots(&turns[0]), [(9, Slot::Prose)]);

        // A notice the chat host could not match to a description names the
        // command by what its summary quoted, the description or the command.
        for body in [described, tests] {
            items[3] = ended("live-notice", "Background command finished", body);
            items[4] = ended("recorded-notice", "Background command finished", body);
            let turns = group(&items, &unasked(), plain);
            assert_eq!(turns.len(), 1, "{body}: {turns:#?}");
            assert_eq!(steps(&turns[0]), [1, 2, 5, 6, 7, 8], "{body}");
        }

        // A failure the row shows, down to its exit code.
        let heading = format!("{described} · failed (exit 2)");
        items[2] = exited(launched("bg", tests, described, ToolStatus::Failed), 2);
        items[3] = ended("live-notice", &heading, tests);
        items[4] = ended("recorded-notice", &heading, tests);
        let turns = group(&items, &unasked(), plain);
        assert_eq!(turns.len(), 1, "{turns:#?}");
        assert_eq!(steps(&turns[0]), [1, 2, 5, 6, 7, 8]);
    }

    /// A notice still stands where the launch's row does not already show how
    /// it ended nearby, or where it is what the agent resumed for.
    #[test]
    fn a_command_notice_still_stands_where_it_says_something_new() {
        let tests = "cargo test";
        let notice = || ended("notice", "Run tests · failed (exit 2)", tests);
        let opens_group = |items: &[Item], case: &str| {
            let at = items.iter().position(|item| item.id == "notice").unwrap();
            let turns = group(items, &unasked(), plain);
            assert!(
                turns.iter().any(|turn| turn.prompt.contains(&at)),
                "{case}: {turns:#?}"
            );
        };
        // The agent ended its turn waiting; the notice resumed it.
        opens_group(
            &[
                text("u1", Role::User, Phase::Final, false),
                exited(launched("bg", tests, "Run tests", ToolStatus::Failed), 2),
                text("a1", Role::Assistant, Phase::Final, false),
                notice(),
                command("c1", ToolStatus::Succeeded),
            ],
            "after the agent spoke",
        );
        // The launch's row still says it runs.
        opens_group(
            &[
                text("u1", Role::User, Phase::Final, false),
                launched("bg", tests, "Run tests", ToolStatus::Running),
                notice(),
                command("c1", ToolStatus::Succeeded),
            ],
            "launch not settled",
        );
        // The launch answered an earlier message, far above.
        opens_group(
            &[
                text("u1", Role::User, Phase::Final, false),
                exited(launched("bg", tests, "Run tests", ToolStatus::Failed), 2),
                text("a1", Role::Assistant, Phase::Final, false),
                text("u2", Role::User, Phase::Final, false),
                command("c1", ToolStatus::Succeeded),
                notice(),
                command("c2", ToolStatus::Succeeded),
            ],
            "launched before the reader's latest message",
        );
        // Another command's notice.
        opens_group(
            &[
                text("u1", Role::User, Phase::Final, false),
                exited(
                    launched("bg", "make docs", "Build docs", ToolStatus::Failed),
                    2,
                ),
                notice(),
                command("c1", ToolStatus::Succeeded),
            ],
            "a different command",
        );
        // The row ended some other way, or with no outcome to show.
        for (status, code) in [
            (ToolStatus::Ended, None),
            (ToolStatus::Stopped, None),
            (ToolStatus::Failed, None),
            (ToolStatus::Failed, Some(1)),
            (ToolStatus::Succeeded, Some(0)),
        ] {
            let mut launch = launched("bg", tests, "Run tests", status);
            if let Some(code) = code {
                launch = exited(launch, code);
            }
            opens_group(
                &[
                    text("u1", Role::User, Phase::Final, false),
                    launch,
                    notice(),
                    command("c1", ToolStatus::Succeeded),
                ],
                &format!("the row says {status:?} {code:?}"),
            );
        }
        // The same command started again, and still running: the notice is
        // taken to be about the latest launch.
        opens_group(
            &[
                text("u1", Role::User, Phase::Final, false),
                exited(launched("bg1", tests, "Run tests", ToolStatus::Failed), 2),
                launched("bg2", tests, "Run tests", ToolStatus::Running),
                notice(),
                command("c1", ToolStatus::Succeeded),
            ],
            "a later launch still running",
        );
        // Launched for the same message, but before the agent last spoke:
        // its row is in a group further up.
        opens_group(
            &[
                text("u1", Role::User, Phase::Final, false),
                exited(launched("bg", tests, "Run tests", ToolStatus::Failed), 2),
                text("a1", Role::Assistant, Phase::Final, false),
                command("c1", ToolStatus::Succeeded),
                notice(),
                command("c2", ToolStatus::Succeeded),
            ],
            "launched in an earlier group",
        );
        // The agent asked the reader something after it.
        let items = [
            text("u1", Role::User, Phase::Final, false),
            exited(launched("bg", tests, "Run tests", ToolStatus::Failed), 2),
            notice(),
        ];
        let at = items.len() - 1;
        let asked = HashSet::from(["notice".to_owned()]);
        let turns = group(&items, &asked, plain);
        assert!(
            turns.iter().any(|turn| turn.prompt.contains(&at)),
            "asked after: {turns:#?}"
        );
    }

    #[test]
    fn a_delivery_opens_the_group_of_the_work_it_prompted() {
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            text("a1", Role::Assistant, Phase::Final, false),
            Item {
                id: "report".into(),
                role: Role::User,
                content: ItemContent::Delivery {
                    kind: chat::DeliveryKind::Report,
                    from: "general-purpose".into(),
                    sender: "a1b2c3d4e5".into(),
                    summary: String::new(),
                    body: "Done".into(),
                },
                started_at: None,
                at: None,
            },
            command("c1", ToolStatus::Succeeded),
            text("a2", Role::Assistant, Phase::Final, false),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[1].prompt, vec![2]);
        assert_eq!(steps(&turns[1]), vec![3]);
        assert_eq!(slots(&turns[1]), vec![(4, Slot::Prose)]);
    }

    #[test]
    fn a_user_message_opens_a_group_and_the_work_it_caused_joins_it() {
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("c1", ToolStatus::Succeeded),
            text("a1", Role::Assistant, Phase::Commentary, false),
            text("r1", Role::Assistant, Phase::Final, true),
            text("a2", Role::Assistant, Phase::Final, false),
            text("u2", Role::User, Phase::Final, false),
            command("c2", ToolStatus::Running),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(
            turns.len(),
            2,
            "the answer closes the first group and the next message opens one"
        );
        assert_eq!(turns[0].prompt, [0]);
        assert_eq!(steps(&turns[0]), [1], "a command is a step");
        assert_eq!(
            slots(&turns[0]),
            [(2, Slot::Commentary), (3, Slot::Thinking), (4, Slot::Prose)],
            "narration, reasoning and the answer each have their own treatment"
        );
        assert!(!turns[0].running);
        assert_eq!(turns[1].prompt, [5]);
        assert_eq!(steps(&turns[1]), [6]);
        assert!(turns[1].running, "a running step marks its own group live");
    }

    #[test]
    fn agent_speech_closes_a_group_so_later_work_is_not_attributed_to_the_prompt() {
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("c1", ToolStatus::Succeeded),
            text("a1", Role::Assistant, Phase::Final, false),
            command("c2", ToolStatus::Succeeded),
            command("c3", ToolStatus::Succeeded),
            text("a2", Role::Assistant, Phase::Final, false),
            text("a3", Role::Assistant, Phase::Final, false),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(turns.len(), 2, "what the agent said in between splits them");
        assert_eq!(steps(&turns[0]), [1]);
        assert_eq!(slots(&turns[0]), [(2, Slot::Prose)]);
        assert!(
            turns[1].prompt.is_empty(),
            "work the agent started on its own has no prompt to invent"
        );
        assert_eq!(
            steps(&turns[1]),
            [3, 4],
            "the steps after the answer belong to the group that follows it"
        );
        assert_eq!(
            slots(&turns[1]),
            [(5, Slot::Prose), (6, Slot::Prose)],
            "one answer arriving as two items is still one answer"
        );
        assert_eq!(
            turns[1].key, "c2",
            "a group is keyed by the item that started it"
        );
    }

    #[test]
    fn a_question_closes_the_group_so_the_answer_starts_new_work() {
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("c1", ToolStatus::Succeeded),
            command("c2", ToolStatus::Succeeded),
        ];
        let asked = HashSet::from(["c1".to_owned()]);
        let turns = group(&items, &asked, plain);
        assert_eq!(
            turns.len(),
            2,
            "being asked something ends the stretch of work that asked"
        );
        assert_eq!(steps(&turns[0]), [1]);
        assert_eq!(steps(&turns[1]), [2]);
        assert_eq!(
            group(&items, &unasked(), plain).len(),
            1,
            "with no question pending the same items are one stretch of work"
        );
    }

    #[test]
    fn every_part_of_one_user_message_shares_the_group_its_activity_belongs_to() {
        let items = vec![
            text("u1/input/0", Role::User, Phase::Final, false),
            Item {
                id: "u1/input/1".into(),
                role: Role::User,
                content: ItemContent::Image {
                    path: "/home/reader/diagram.png".into(),
                    description: "User attachment".into(),
                    reference: None,
                },
                started_at: None,
                at: None,
            },
            command("c1", ToolStatus::Succeeded),
            text("a1", Role::Assistant, Phase::Final, false),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(
            turns.len(),
            1,
            "a prompt and its attachment are one message, not two groups"
        );
        assert_eq!(turns[0].prompt, [0, 1]);
        assert_eq!(
            steps(&turns[0]),
            [2],
            "the work stays attached to the message that caused it"
        );
        assert_eq!(turns[0].prose.len(), 1);
    }

    #[test]
    fn a_group_claims_no_outcome_until_a_step_reports_one() {
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            text("r1", Role::Assistant, Phase::Final, true),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(
            turns[0].glyph(),
            None,
            "reasoning carries no status, so nothing may claim success yet"
        );
        assert_eq!(
            turns[0].summary, "",
            "a group that did no work has no strip to caption"
        );
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("c1", ToolStatus::Failed),
            command("c2", ToolStatus::Running),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(
            turns[0].glyph(),
            Some(ToolStatus::Running.into()),
            "a live group reports that it is live; the step that failed says so on its own row"
        );
        assert_eq!(
            turns[0].summary, "Ran 2 commands",
            "still working outranks how the finished steps went"
        );
    }

    #[test]
    fn a_collapsed_group_keeps_earlier_failures_visible_after_later_success() {
        for items in [
            vec![
                text("u1", Role::User, Phase::Final, false),
                command("c1", ToolStatus::Failed),
                command("c2", ToolStatus::Succeeded),
            ],
            vec![
                text("u1", Role::User, Phase::Final, false),
                command("c1", ToolStatus::Succeeded),
                command("c2", ToolStatus::Failed),
            ],
        ] {
            let turns = group(&items, &unasked(), plain);
            assert_eq!(
                turns[0].outcome,
                Some(ToolStatus::Failed),
                "later success must not hide a failed command in a collapsed group"
            );
            assert_eq!(turns[0].summary, "Ran 2 commands · 1 failed");
            assert_eq!(
                turns[0].glyph(),
                Some(Status::PartlyFailed),
                "one failure beside a success is marked as partial, not as the whole group failing"
            );
        }
    }

    #[test]
    fn a_collapsed_group_counts_how_many_of_its_steps_failed() {
        let summary_and_glyph = |statuses: &[ToolStatus]| {
            let mut items = vec![text("u1", Role::User, Phase::Final, false)];
            items.extend(
                statuses
                    .iter()
                    .enumerate()
                    .map(|(index, status)| command(&format!("c{index}"), *status)),
            );
            let turns = group(&items, &unasked(), plain);
            (turns[0].summary.clone(), turns[0].glyph())
        };
        use ToolStatus::{Failed, Succeeded};
        assert_eq!(
            summary_and_glyph(&[Failed, Succeeded, Failed]),
            (
                "Ran 3 commands · 2 failed".to_owned(),
                Some(Status::PartlyFailed)
            )
        );
        assert_eq!(
            summary_and_glyph(&[Failed, Failed]),
            (
                "Ran 2 commands · all failed".to_owned(),
                Some(Failed.into())
            ),
            "where every step failed the group keeps the full error mark"
        );
        assert_eq!(
            summary_and_glyph(&[Failed, Failed, Failed]),
            (
                "Ran 3 commands · all failed".to_owned(),
                Some(Failed.into())
            )
        );
        assert_eq!(
            summary_and_glyph(&[Succeeded, Succeeded]),
            ("Ran 2 commands".to_owned(), Some(Succeeded.into())),
            "a group in which everything worked is unchanged"
        );
        assert_eq!(
            summary_and_glyph(&[Failed]),
            ("Ran cargo check".to_owned(), Some(Failed.into())),
            "a lone step's failure is its mark's alone"
        );
    }

    #[test]
    fn failures_are_counted_alike_across_every_kind_of_step() {
        let edit = |id: &str, path: &str, status: ToolStatus| Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Changes {
                changes: vec![FileChange {
                    lines: crate::chat::LineOrigin::File,
                    path: path.into(),
                    kind: ChangeKind::Updated,
                    diff: String::new(),
                }],
                status,
            },
            started_at: None,
            at: None,
        };
        let read = |id: &str, status: ToolStatus| {
            let mut item = command(id, status);
            if let ItemContent::Command { action, label, .. } = &mut item.content {
                *action = CommandAction::Read;
                *label = "src/app.rs".into();
            }
            item
        };
        let tool = |id: &str, status: ToolStatus| Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Tool {
                name: "mcp__linear__get_issue".into(),
                input: String::new(),
                output: String::new(),
                status,
            },
            started_at: None,
            at: None,
        };
        let summary_and_glyph = |steps: Vec<Item>| {
            let mut items = vec![text("u1", Role::User, Phase::Final, false)];
            items.extend(steps);
            let turns = group(&items, &unasked(), plain);
            (turns[0].summary.clone(), turns[0].glyph())
        };
        use ToolStatus::{Failed, Succeeded};
        assert_eq!(
            summary_and_glyph(vec![
                edit("e1", "a.rs", Failed),
                edit("e2", "b.rs", Succeeded),
            ]),
            (
                "Edited 2 files · 1 failed".to_owned(),
                Some(Status::PartlyFailed)
            )
        );
        // A failed edit retried on the same file is two edits to one file,
        // so the count of failures lines up with what the line counted.
        assert_eq!(
            summary_and_glyph(vec![
                edit("e1", "a.rs", Failed),
                edit("e2", "a.rs", Succeeded),
            ]),
            (
                "Made 2 edits to a file · 1 failed".to_owned(),
                Some(Status::PartlyFailed)
            )
        );
        assert_eq!(
            summary_and_glyph(vec![
                edit("e1", "a.rs", Succeeded),
                edit("e2", "a.rs", Succeeded),
            ])
            .0,
            "Edited a file",
            "with nothing to count against them, edits are named by their files"
        );
        let mut patch = edit("e1", "a.rs", Failed);
        if let ItemContent::Changes { changes, .. } = &mut patch.content {
            let mut other = changes[0].clone();
            other.path = "b.rs".into();
            changes.push(other);
        }
        assert_eq!(
            summary_and_glyph(vec![patch, command("c1", Succeeded)]).0,
            "Made an edit to 2 files, ran a command · 1 failed"
        );
        // An edit that named no file is counted without one.
        let unnamed = |id: &str, status: ToolStatus| {
            let mut item = edit(id, "a.rs", status);
            if let ItemContent::Changes { changes, .. } = &mut item.content {
                changes.clear();
            }
            item
        };
        assert_eq!(
            summary_and_glyph(vec![unnamed("e1", Failed), command("c1", Succeeded)]).0,
            "Made an edit, ran a command · 1 failed"
        );
        assert_eq!(
            summary_and_glyph(vec![unnamed("e1", Failed), unnamed("e2", Succeeded)]).0,
            "Made 2 edits · 1 failed"
        );
        assert_eq!(
            summary_and_glyph(vec![read("r1", Failed), read("r2", Failed)]),
            ("Read 2 files · all failed".to_owned(), Some(Failed.into()))
        );
        assert_eq!(
            summary_and_glyph(vec![tool("t1", Succeeded), tool("t2", Failed)]),
            (
                "Used 2 tools · 1 failed".to_owned(),
                Some(Status::PartlyFailed)
            )
        );
        assert_eq!(
            summary_and_glyph(vec![
                edit("e1", "a.rs", Succeeded),
                command("c1", Failed),
                read("r1", Succeeded),
                tool("t1", Failed),
            ]),
            (
                "Edited a file, ran a command, read a file, used a tool · 2 failed".to_owned(),
                Some(Status::PartlyFailed)
            ),
            "mixed kinds of step are counted together, after the line that names them"
        );
        assert_eq!(
            summary_and_glyph(vec![edit("e1", "a.rs", Failed), command("c1", Failed)]),
            (
                "Edited a file, ran a command · all failed".to_owned(),
                Some(Failed.into())
            )
        );
    }

    #[test]
    fn a_collapsed_group_counts_refusals_and_keeps_one_before_later_success() {
        let summary_and_glyph = |statuses: &[ToolStatus]| {
            let mut items = vec![text("u1", Role::User, Phase::Final, false)];
            items.extend(
                statuses
                    .iter()
                    .enumerate()
                    .map(|(index, status)| command(&format!("c{index}"), *status)),
            );
            let turns = group(&items, &unasked(), plain);
            (turns[0].summary.clone(), turns[0].glyph())
        };
        let summary = |statuses: &[ToolStatus]| summary_and_glyph(statuses).0;
        use ToolStatus::{Denied, Failed, Succeeded};
        for statuses in [[Denied, Succeeded], [Succeeded, Denied]] {
            assert_eq!(
                summary_and_glyph(&statuses),
                ("Ran 2 commands · 1 denied".to_owned(), Some(Denied.into())),
                "later success must not hide a refused step, in words or in its mark"
            );
        }
        // None of them ran.
        assert_eq!(
            summary(&[Denied, Denied]),
            "Tried to run 2 commands · all denied"
        );
        assert_eq!(
            summary_and_glyph(&[Failed, Denied, Succeeded]),
            (
                "Ran 3 commands · 1 failed, 1 denied".to_owned(),
                Some(Status::PartlyFailed)
            )
        );
        assert_eq!(
            summary_and_glyph(&[Failed, Denied]),
            (
                "Ran 2 commands · 1 failed, 1 denied".to_owned(),
                Some(Failed.into())
            ),
            "where nothing went through, the group keeps the full error mark"
        );
        assert_eq!(summary(&[Denied]), "Tried to run cargo check");
    }

    #[test]
    fn a_counted_refusal_keeps_how_its_group_ended() {
        let summary_and_glyph = |statuses: &[ToolStatus]| {
            let mut items = vec![text("u1", Role::User, Phase::Final, false)];
            items.extend(
                statuses
                    .iter()
                    .enumerate()
                    .map(|(index, status)| command(&format!("c{index}"), *status)),
            );
            let turns = group(&items, &unasked(), plain);
            (turns[0].summary.clone(), turns[0].glyph())
        };
        use ToolStatus::{Denied, Ended, Stopped, Waiting};
        assert_eq!(
            summary_and_glyph(&[Denied, Waiting]),
            ("Ran 2 commands · 1 denied".to_owned(), Some(Waiting.into())),
            "work still waiting on the background says so by its mark, once"
        );
        assert_eq!(
            summary_and_glyph(&[Denied, Stopped]),
            (
                "Ran 2 commands · 1 denied · stopped".to_owned(),
                Some(Denied.into())
            ),
            "a stop after a refusal is still said, and the refusal keeps its mark"
        );
        assert_eq!(
            summary_and_glyph(&[Denied, Ended]),
            (
                "Ran 2 commands · 1 denied · ended".to_owned(),
                Some(Denied.into())
            )
        );
    }

    #[test]
    fn a_card_reports_its_own_outcome_and_not_the_strip_beside_it() {
        use crate::chat::coordination::{Act, Coordination, Kind, Outbound, OutboundKind, Text};
        let reading = |kind| {
            Coordinated::new(Coordination {
                kind,
                outcome: Default::default(),
                subagents: Vec::new(),
                cli: true,
                sequence: None,
            })
        };
        let lookup = reading(Kind::Act(Act::Whoami));
        let message = reading(Kind::Message(Outbound {
            kind: OutboundKind::Send,
            to: "db8a852c".into(),
            body: Text::Inline("hello".into()),
            summary: String::new(),
            waits: false,
        }));
        let coordinated = |item: &Item| match item.id.as_str() {
            "whoami" => Some(&lookup),
            "send" => Some(&message),
            _ => None,
        };
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("whoami", ToolStatus::Succeeded),
            command("send", ToolStatus::Failed),
        ];
        let turns = group(&items, &unasked(), coordinated);
        assert_eq!(steps(&turns[0]), [1]);
        assert_eq!(slots(&turns[0]), [(2, Slot::Card)]);
        assert_eq!(
            turns[0].summary, "Looked up this session",
            "the refused message says so on its card; the lookup went fine"
        );
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("whoami", ToolStatus::Succeeded),
            command("send", ToolStatus::Running),
        ];
        let turns = group(&items, &unasked(), coordinated);
        assert_eq!(
            turns[0].glyph(),
            Some(ToolStatus::Running.into()),
            "waiting on a card's answer is still work in progress"
        );
    }

    #[test]
    fn a_group_is_measured_from_its_first_item_to_its_last() {
        let items = vec![
            stamped(text("u1", Role::User, Phase::Final, false), 1_000),
            stamped(command("c1", ToolStatus::Succeeded), 1_500),
            stamped(text("a1", Role::Assistant, Phase::Final, false), 3_500),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(
            turns[0].working_for(9_000),
            Some(2_500),
            "a finished group is measured by its own span, not against now"
        );
        let items = vec![
            stamped(text("u1", Role::User, Phase::Final, false), 1_000),
            stamped(command("c1", ToolStatus::Running), 1_200),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(
            turns[0].working_for(9_000),
            Some(8_000),
            "a running group counts up to now"
        );
        let undated = vec![text("u1", Role::User, Phase::Final, false)];
        assert_eq!(
            group(&undated, &unasked(), plain)[0].working_for(9_000),
            None,
            "a transcript stored without stamps reports no duration at all"
        );
        // A resumed session's history reaches the store unstamped, so a group
        // that mixes it with live work reports the part it can account for.
        let mixed = vec![
            text("u1", Role::User, Phase::Final, false),
            stamped(command("c1", ToolStatus::Succeeded), 2_000),
            stamped(text("a1", Role::Assistant, Phase::Final, false), 2_600),
        ];
        assert_eq!(
            group(&mixed, &unasked(), plain)[0].working_for(9_000),
            Some(600)
        );
    }

    #[test]
    fn finished_group_includes_late_updates_to_earlier_items() {
        let mut tool = command("c1", ToolStatus::Succeeded);
        tool.started_at = Some(1_000);
        tool.at = Some(5_000);
        let mut reasoning = text("r1", Role::Assistant, Phase::Final, true);
        reasoning.started_at = Some(2_000);
        reasoning.at = Some(3_000);
        let turns = group(&[tool, reasoning], &unasked(), plain);
        assert_eq!(turns[0].working_for(9_000), Some(4_000));
    }

    #[test]
    fn streamed_tool_duration_keeps_its_first_observation() {
        let mut tool = command("c1", ToolStatus::Running);
        tool.started_at = Some(1_000);
        tool.at = Some(5_950);
        let first = group(&[tool.clone()], &unasked(), plain);
        assert_eq!(first[0].working_for(6_000), Some(5_000));
        assert_eq!(first[0].duration_label(6_000).as_deref(), Some("5s"));
        assert_eq!(
            first[0].duration_label(6_999),
            first[0].duration_label(6_000)
        );
        assert_eq!(first[0].duration_label(7_000).as_deref(), Some("6s"));
        tool.at = Some(6_050);
        let updated = group(&[tool.clone()], &unasked(), plain);
        assert_eq!(updated[0].working_for(6_100), Some(5_100));
        if let ItemContent::Command { status, .. } = &mut tool.content {
            *status = ToolStatus::Succeeded;
        }
        let finished = group(&[tool], &unasked(), plain);
        assert_eq!(finished[0].working_for(90_000), Some(5_050));
        assert_eq!(finished[0].duration_label(90_000).as_deref(), Some("5s"));
    }

    #[test]
    fn running_timer_handles_subsecond_and_minute_boundaries() {
        let mut tool = command("c1", ToolStatus::Running);
        tool.started_at = Some(1_000);
        tool.at = Some(1_100);
        let turns = group(&[tool], &unasked(), plain);
        // Under a second shows no time rather than "0s".
        assert_eq!(turns[0].duration_label(999), None);
        assert_eq!(turns[0].duration_label(1_999), None);
        assert_eq!(turns[0].duration_label(2_000).as_deref(), Some("1s"));
        assert_eq!(turns[0].duration_label(60_999).as_deref(), Some("59s"));
        assert_eq!(turns[0].duration_label(61_000).as_deref(), Some("1m 0s"));
    }

    #[test]
    fn activity_before_any_user_message_forms_a_promptless_group() {
        let items = vec![
            text("a1", Role::Assistant, Phase::Final, false),
            text("u1", Role::User, Phase::Final, false),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(turns.len(), 2);
        assert!(
            turns[0].prompt.is_empty(),
            "history must not invent a prompt"
        );
        assert_eq!(slots(&turns[0]), [(0, Slot::Prose)]);
        assert_eq!(
            turns[0].key, "a1",
            "the group is keyed by the item that started it, prompt or not"
        );
        assert_eq!(turns[1].prompt, [1]);
    }

    /// A notice used to be dropped from the transcript and the newest one
    /// pinned above it as a heading. It belongs in the conversation, reading
    /// as the aside it is, between the work that preceded and followed it.
    #[test]
    fn a_notice_is_narration_inside_the_work_it_lands_in() {
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("c1", ToolStatus::Succeeded),
            text("s1", Role::System, Phase::Final, false),
            command("c2", ToolStatus::Succeeded),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(
            turns.len(),
            2,
            "later tools must not move ahead of the notice"
        );
        assert_eq!(
            slots(&turns[0]),
            [(2, Slot::Commentary)],
            "a notice recedes to the treatment narration gets"
        );
        assert_eq!(
            steps(&turns[0]),
            [1],
            "the notice is not counted as work the agent did"
        );
    }

    #[test]
    fn reasoning_before_work_is_listed_among_its_steps() {
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            text("r1", Role::Assistant, Phase::Final, true),
            command("c1", ToolStatus::Succeeded),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(
            turns.len(),
            1,
            "the thought does not split the prompt from its work"
        );
        assert_eq!(
            turns[0].steps,
            [
                Placed {
                    index: 1,
                    slot: Slot::Thinking
                },
                Placed {
                    index: 2,
                    slot: Slot::Step
                }
            ],
            "it is listed in its own slot, where it fell"
        );
        assert!(slots(&turns[0]).is_empty());
        assert_eq!(
            turns[0].summary, "Ran cargo check",
            "and it does not count toward what the strip says was done"
        );
    }

    /// A long stretch of work that thinks between its commands was a column
    /// of one-step rows, a thought between each: every readable thought
    /// ended its group. The thoughts are part of the work.
    #[test]
    fn readable_thoughts_between_commands_keep_them_in_one_group() {
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("c1", ToolStatus::Succeeded),
            text("r1", Role::Assistant, Phase::Final, true),
            command("c2", ToolStatus::Failed),
            text("r2", Role::Assistant, Phase::Final, true),
            command("c3", ToolStatus::Succeeded),
            text("answer", Role::Assistant, Phase::Final, false),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(turns.len(), 1);
        assert_eq!(steps(&turns[0]), [1, 2, 3, 4, 5]);
        assert_eq!(turns[0].work().count(), 3);
        assert_eq!(slots(&turns[0]), [(6, Slot::Prose)]);
        assert_eq!(turns[0].summary, "Ran 3 commands · 1 failed");
    }

    /// Narration still hands back: the work after it is a group of its own,
    /// which the thoughts that led to it open, rather than trailing the
    /// words before.
    #[test]
    fn thoughts_after_narration_open_the_work_they_led_to() {
        for narration in [Phase::Final, Phase::Commentary] {
            let items = vec![
                text("u1", Role::User, Phase::Final, false),
                command("c1", ToolStatus::Succeeded),
                text("said", Role::Assistant, narration, false),
                text("r1", Role::Assistant, Phase::Final, true),
                command("c2", ToolStatus::Succeeded),
            ];
            let turns = group(&items, &unasked(), plain);
            assert_eq!(turns.len(), 2, "{narration:?}");
            assert_eq!(steps(&turns[0]), [1]);
            assert_eq!(slots(&turns[0]).len(), 1, "only the narration");
            assert_eq!(steps(&turns[1]), [3, 4], "{narration:?}");
            assert_eq!(turns[1].summary, "Ran cargo check");
        }
    }

    /// A row says where a leading `cd` took a command when that is not
    /// where it would have run anyway, and names a search or listing of
    /// where it already was by that alone.
    #[test]
    fn a_command_says_where_a_leading_cd_took_it() {
        let said = |line: &str, status, moved| {
            command_said(
                &command_reading::read(line),
                status,
                &|path| format!("p/{path}"),
                moved,
            )
        };
        let ok = ToolStatus::Succeeded;
        assert_eq!(
            said("cd /else && make", ok, Some("/else")).line(),
            "Ran make in /else"
        );
        assert_eq!(said("cd /work && make", ok, None).line(), "Ran make");
        assert_eq!(said("cd src && ls", ok, Some("src")).line(), "Listed src");
        assert_eq!(said("ls", ok, None).line(), "Listed files");
        assert_eq!(said("rg foo .", ok, None).line(), "Searched for foo");
        assert_eq!(
            said("rg foo lib", ok, None).line(),
            "Searched for foo in p/lib"
        );
        let read = said("cat a.rs", ToolStatus::Failed, None);
        assert_eq!(
            (read.line(), read.path),
            ("Tried to read p/a.rs".to_owned(), true)
        );
        assert_eq!(said("cat a.rs b.rs", ok, None).line(), "Read a.rs, b.rs");
        assert_eq!(
            said("rm -rf x", ToolStatus::Denied, None).line(),
            "Tried to run rm -rf x"
        );
    }

    /// The time of thoughts that open the next group is that group's.
    #[test]
    fn thoughts_that_leave_for_the_next_group_take_their_time() {
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
            timed(
                text("said", Role::Assistant, Phase::Commentary, false),
                2_000,
                3_000,
            ),
            thought("r1", "**Weighing it**\n\nTwo ways.", 3_000, 9_000),
            timed(command("c2", ToolStatus::Succeeded), 9_000, 10_000),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(steps(&turns[1]), [3, 4]);
        assert_eq!(turns[0].working_for(u64::MAX), Some(2_000));
        assert_eq!(turns[1].working_for(u64::MAX), Some(7_000));
    }

    /// A thought still being written at the end is the group at work.
    #[test]
    fn a_thought_being_written_keeps_its_group_working() {
        struct Working;
        impl<'c> Presented<'c> for Working {
            fn coordinated(&self, _item: &Item) -> Option<&'c Coordinated> {
                None
            }
            fn working(&self) -> bool {
                true
            }
        }
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("c1", ToolStatus::Succeeded),
            command("c2", ToolStatus::Succeeded),
            text("r1", Role::Assistant, Phase::Final, true),
        ];
        let turns = group(&items, &unasked(), Working);
        assert_eq!(steps(&turns[0]), [1, 2, 3]);
        assert!(turns[0].running);
        assert!(!group(&items, &unasked(), plain)[0].running);
    }

    /// Shell commands that only read, searched or listed are counted as
    /// what they did, without the `cd` that led them.
    #[test]
    fn shell_commands_are_counted_by_what_they_did() {
        let shell = |id: &str, line: &str| {
            let mut item = command(id, ToolStatus::Succeeded);
            let ItemContent::Command { command, .. } = &mut item.content else {
                unreachable!()
            };
            *command = line.to_owned();
            item
        };
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            shell("c1", "cd /work && sed -n '1,80p' src/a.rs"),
            shell("c2", "cat src/b.rs src/c.rs"),
            shell("c3", "rg -n TODO src"),
            shell("c4", "cd /work && cargo test"),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(turns[0].summary, "Ran a command, read 3 files, searched");
        let lone = group(&items[..2], &unasked(), plain);
        assert_eq!(lone[0].summary, "Read src/a.rs");
        let ran = group(&[items[0].clone(), items[4].clone()], &unasked(), plain);
        assert_eq!(ran[0].summary, "Ran cargo test");
    }

    #[test]
    fn a_notice_with_no_body_is_not_rendered_at_all() {
        // Two `System` headings used to open every conversation, one of them
        // with no body whatsoever, drawn as an empty rectangle.
        let empty = Item {
            id: "s1".into(),
            role: Role::System,
            content: ItemContent::Text {
                text: "   \n".into(),
                thinking: false,
                phase: Phase::Final,
            },
            started_at: None,
            at: None,
        };
        assert_eq!(
            group(std::slice::from_ref(&empty), &unasked(), plain).len(),
            0
        );
        assert_eq!(group::<Item>(&[], &unasked(), plain).len(), 0);
        // A message that has not streamed its first bytes yet is the same
        // shape, and must come back once it has them.
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            empty,
            text("a1", Role::Assistant, Phase::Final, false),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(turns.len(), 1);
        assert_eq!(
            slots(&turns[0]),
            [(2, Slot::Prose)],
            "only the item with a body occupies a slot"
        );
    }

    /// What the Claude adapter makes of a thinking block. Most arrive as
    /// `{"type":"thinking","thinking":"","signature":"…"}`, and a redacted
    /// one is given a placeholder; Codex can send an empty summary part.
    fn thought(id: &str, body: &str, started_at: u64, at: u64) -> Item {
        Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Text {
                text: body.into(),
                thinking: true,
                phase: Phase::Commentary,
            },
            started_at: Some(started_at),
            at: Some(at),
        }
    }

    fn timed(mut item: Item, started_at: u64, at: u64) -> Item {
        item.started_at = Some(started_at);
        item.at = Some(at);
        item
    }

    #[test]
    fn reasoning_with_nothing_to_read_neither_draws_nor_splits_its_commands() {
        for body in ["", "  \n", "[Redacted thinking]", "** **"] {
            let items = vec![
                text("prompt", Role::User, Phase::Final, false),
                thought("t1", body, 1_000, 2_000),
                timed(command("c1", ToolStatus::Succeeded), 2_000, 3_000),
                thought("t2", body, 3_000, 13_000),
                timed(command("c2", ToolStatus::Succeeded), 13_000, 14_000),
                thought("t3", body, 14_000, 14_200),
                timed(command("c3", ToolStatus::Succeeded), 14_200, 15_000),
                thought("t4", body, 15_000, 23_000),
                timed(
                    text("answer", Role::Assistant, Phase::Final, false),
                    23_000,
                    24_000,
                ),
            ];
            let turns = group(&items, &unasked(), plain);
            assert_eq!(turns.len(), 1, "{body:?}");
            assert_eq!(steps(&turns[0]), [2, 4, 6], "one group of commands");
            assert_eq!(slots(&turns[0]), [(8, Slot::Prose)], "no thought rows");
            assert_eq!(turns[0].summary, "Ran 3 commands");
            // The first thought began the work and the last one ran until
            // the answer: both still count.
            assert_eq!(turns[0].working_for(u64::MAX), Some(23_000));
        }
    }

    #[test]
    fn reasoning_with_a_summary_keeps_its_row_among_contentless_thoughts() {
        let items = vec![
            text("prompt", Role::User, Phase::Final, false),
            thought("empty", "", 1_000, 2_000),
            timed(command("c1", ToolStatus::Succeeded), 2_000, 3_000),
            thought(
                "summarized",
                "**Checking the build**\n\nIt fails.",
                3_000,
                5_000,
            ),
            timed(command("c2", ToolStatus::Succeeded), 5_000, 6_000),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(turns.len(), 1);
        assert_eq!(steps(&turns[0]), [2, 3, 4]);
        assert_eq!(turns[0].steps[1].slot, Slot::Thinking);
        assert!(slots(&turns[0]).is_empty());
    }

    #[test]
    fn a_question_after_contentless_reasoning_still_ends_its_group() {
        let items = vec![
            text("prompt", Role::User, Phase::Final, false),
            timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
            thought("t", "", 2_000, 3_000),
            timed(command("c2", ToolStatus::Succeeded), 5_000, 6_000),
        ];
        let asked = HashSet::from(["t".to_owned()]);
        let turns = group(&items, &asked, plain);
        assert_eq!(turns.len(), 2, "the work after the answer is its own group");
        assert_eq!(steps(&turns[0]), [1]);
        assert_eq!(steps(&turns[1]), [3]);
        assert_eq!(turns[0].working_for(u64::MAX), Some(2_000));
    }

    #[test]
    fn contentless_reasoning_after_an_answer_counts_toward_the_work_it_led_to() {
        let items = vec![
            text("prompt", Role::User, Phase::Final, false),
            timed(
                text("said", Role::Assistant, Phase::Final, false),
                1_000,
                2_000,
            ),
            thought("t", "", 2_000, 9_000),
            timed(command("c", ToolStatus::Succeeded), 9_000, 10_000),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(turns.len(), 2);
        assert_eq!(steps(&turns[1]), [3]);
        assert!(slots(&turns[1]).is_empty());
        assert_eq!(turns[1].working_for(u64::MAX), Some(8_000));
        // While the agent is still thinking, nothing new is drawn: the
        // working indicator says so.
        let thinking = group(&items[..3], &unasked(), plain);
        assert_eq!(thinking.len(), 1);
        assert_eq!(slots(&thinking[0]), [(1, Slot::Prose)]);
        assert!(group(&[thought("alone", "", 0, 1)], &unasked(), plain).is_empty());
    }

    /// Grouping for an agent still at work on the newest item.
    struct Working;

    impl<'c> Presented<'c> for Working {
        fn coordinated(&self, _item: &Item) -> Option<&'c Coordinated> {
            None
        }
        fn working(&self) -> bool {
            true
        }
    }

    #[test]
    fn a_group_keeps_counting_while_the_agent_thinks_after_its_steps() {
        let items = vec![
            text("prompt", Role::User, Phase::Final, false),
            timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
            timed(command("c2", ToolStatus::Succeeded), 2_000, 3_000),
            thought("t", "", 3_000, 4_000),
        ];
        let turns = group(&items, &unasked(), Working);
        assert!(
            turns[0].running,
            "the hidden thought is work still going on"
        );
        assert_eq!(turns[0].working_for(20_000), Some(19_000));
        assert_eq!(turns[0].summary, "Ran 2 commands");
        // Once the agent stops, the group ends where its thinking did.
        let turns = group(&items, &unasked(), plain);
        assert!(!turns[0].running);
        assert_eq!(turns[0].working_for(20_000), Some(3_000));
        // A thought that is not the newest item has finished.
        let mut later = items.clone();
        later.push(timed(command("c3", ToolStatus::Succeeded), 4_000, 5_000));
        assert!(!group(&later, &unasked(), Working)[0].running);
    }

    #[test]
    fn a_lone_step_followed_by_thinking_keeps_its_group_thinking() {
        let items = vec![
            text("prompt", Role::User, Phase::Final, false),
            timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
            thought("t", "", 2_000, 3_000),
        ];
        let turns = group(&items, &unasked(), Working);
        assert!(turns[0].thinking);
        assert!(
            turns[0].running && !turns[0].summary.contains(" · "),
            "{}",
            turns[0].summary
        );
        assert!(!group(&items, &unasked(), plain)[0].thinking);
    }

    #[test]
    fn thinking_after_the_agent_spoke_does_not_restart_its_group() {
        let items = vec![
            text("prompt", Role::User, Phase::Final, false),
            timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
            timed(
                text("said", Role::Assistant, Phase::Final, false),
                2_000,
                3_000,
            ),
            thought("t", "", 3_000, 4_000),
        ];
        let turns = group(&items, &unasked(), Working);
        assert_eq!(turns.len(), 1);
        assert!(!turns[0].running, "the thought belongs to work not begun");
    }

    fn pauses(turn: &Turn) -> Vec<(usize, usize, u64)> {
        turn.pauses
            .iter()
            .map(|pause| (pause.after, pause.index, pause.millis))
            .collect()
    }

    #[test]
    fn an_open_strip_lists_long_hidden_thinking_where_it_fell() {
        let items = vec![
            text("prompt", Role::User, Phase::Final, false),
            thought("t0", "", 500, 1_000),
            timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
            // A run of two thoughts is one stretch of thinking.
            thought("t1", "", 2_000, 9_000),
            thought("t2", "[Redacted thinking]", 9_000, 19_000),
            timed(command("c2", ToolStatus::Succeeded), 19_000, 20_000),
            // The ordinary pause between steps stays hidden.
            thought("t3", "", 20_000, 21_500),
            timed(command("c3", ToolStatus::Succeeded), 21_500, 22_000),
            thought("t4", "", 22_000, 25_000),
            timed(
                text("answer", Role::Assistant, Phase::Final, false),
                25_000,
                26_000,
            ),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(turns.len(), 1);
        assert_eq!(steps(&turns[0]), [2, 5, 7]);
        assert_eq!(pauses(&turns[0]), [(1, 3, 17_000), (3, 8, 3_000)]);
        assert_eq!(
            turns[0].summary, "Ran 3 commands",
            "the header is unchanged"
        );
        assert_eq!(turns[0].working_for(u64::MAX), Some(25_500));
    }

    #[test]
    fn thinking_still_going_on_is_not_listed_until_it_ends() {
        let items = vec![
            text("prompt", Role::User, Phase::Final, false),
            timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
            timed(command("c2", ToolStatus::Succeeded), 2_000, 3_000),
            thought("t", "", 3_000, 9_000),
        ];
        assert!(pauses(&group(&items, &unasked(), Working)[0]).is_empty());
        assert_eq!(
            pauses(&group(&items, &unasked(), plain)[0]),
            [(2, 3, 6_000)]
        );
    }

    #[test]
    fn thinking_after_an_answer_opens_the_strip_of_the_work_it_led_to() {
        let items = vec![
            text("prompt", Role::User, Phase::Final, false),
            timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
            timed(
                text("said", Role::Assistant, Phase::Final, false),
                2_000,
                3_000,
            ),
            thought("t", "", 3_000, 9_000),
            timed(command("c2", ToolStatus::Succeeded), 9_000, 10_000),
            timed(command("c3", ToolStatus::Succeeded), 10_000, 11_000),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(turns.len(), 2);
        assert!(pauses(&turns[0]).is_empty());
        assert_eq!(pauses(&turns[1]), [(0, 3, 6_000)]);
        assert_eq!(turns[1].working_for(u64::MAX), Some(8_000));
    }

    #[test]
    fn a_question_ends_the_thinking_listed_before_it() {
        let items = vec![
            text("prompt", Role::User, Phase::Final, false),
            timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
            timed(command("c2", ToolStatus::Succeeded), 2_000, 3_000),
            thought("before", "", 3_000, 6_000),
            // Answered a minute later.
            thought("after", "", 60_000, 65_000),
            timed(command("c3", ToolStatus::Succeeded), 65_000, 66_000),
            timed(command("c4", ToolStatus::Succeeded), 66_000, 67_000),
        ];
        let asked = HashSet::from(["before".to_owned()]);
        let turns = group(&items, &asked, plain);
        assert_eq!(turns.len(), 2);
        assert_eq!(pauses(&turns[0]), [(2, 3, 3_000)]);
        assert_eq!(pauses(&turns[1]), [(0, 4, 5_000)]);
        // Thinking after an answer ends at a question too, whether it would
        // have led the next strip or followed the group's prose.
        for (said, phase) in [("answer", Phase::Final), ("progress", Phase::Commentary)] {
            let mut items = items.clone();
            items.insert(
                3,
                timed(text(said, Role::Assistant, phase, false), 3_000, 3_000),
            );
            let turns = group(&items, &asked, plain);
            let last = turns.last().expect("the work after the question");
            assert_eq!(steps(last), [6, 7], "{said}");
            assert_eq!(pauses(last), [(0, 5, 5_000)], "{said}");
        }
    }

    #[test]
    fn a_question_ends_the_thinking_counted_toward_the_next_group() {
        let items = vec![
            text("prompt", Role::User, Phase::Final, false),
            timed(
                text("answer", Role::Assistant, Phase::Final, false),
                1_000,
                2_000,
            ),
            thought("before", "", 2_000, 5_000),
            // Answered a minute later.
            thought("after", "", 60_000, 63_000),
            timed(command("c", ToolStatus::Succeeded), 63_000, 64_000),
        ];
        let asked = HashSet::from(["before".to_owned()]);
        let turns = group(&items, &asked, plain);
        let last = turns.last().expect("the work after the question");
        assert_eq!(steps(last), [4]);
        // Neither the thought before the question nor the reader's minute
        // counts toward the work the answer led to.
        assert_eq!(last.working_for(u64::MAX), Some(4_000));
        assert_eq!(
            group(&items, &unasked(), plain)
                .last()
                .expect("the work after the answer")
                .working_for(u64::MAX),
            Some(62_000),
            "unasked, the same thinking leads to the work after it"
        );
    }

    #[test]
    fn a_group_waiting_on_a_question_after_its_thinking_stops_counting() {
        let items = vec![
            text("prompt", Role::User, Phase::Final, false),
            timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
            timed(command("c2", ToolStatus::Succeeded), 2_000, 3_000),
            thought("before", "", 3_000, 6_000),
        ];
        let asked = HashSet::from(["before".to_owned()]);
        let turns = group(&items, &asked, Working);
        assert_eq!(turns.len(), 1);
        assert!(!turns[0].running);
        assert!(!turns[0].thinking);
        assert_eq!(pauses(&turns[0]), [(2, 3, 3_000)]);
    }

    #[test]
    fn thinking_after_a_groups_narration_leaves_its_strip_finished() {
        let items = vec![
            text("prompt", Role::User, Phase::Final, false),
            timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
            timed(
                text("progress", Role::Assistant, Phase::Commentary, false),
                2_000,
                3_000,
            ),
            thought("t", "", 3_000, 9_000),
        ];
        let turns = group(&items, &unasked(), Working);
        assert_eq!(turns.len(), 1);
        assert!(!turns[0].running, "the thought fell below the strip");
        assert!(!turns[0].thinking);
        assert!(turns[0].pauses.is_empty());
    }

    #[test]
    fn thinking_below_a_strip_is_not_listed_in_it() {
        let items = vec![
            text("prompt", Role::User, Phase::Final, false),
            timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
            timed(command("c2", ToolStatus::Succeeded), 2_000, 3_000),
            timed(
                text("progress", Role::Assistant, Phase::Commentary, false),
                3_000,
                4_000,
            ),
            thought("t", "", 4_000, 9_000),
            timed(command("c3", ToolStatus::Succeeded), 9_000, 10_000),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(turns.len(), 2);
        assert!(turns.iter().all(|turn| turn.pauses.is_empty()));
    }

    #[test]
    fn a_thought_gaining_its_first_readable_line_changes_structure() {
        use std::sync::Arc;
        let before = vec![Arc::new(thought("t", "", 0, 1))];
        let after = vec![Arc::new(thought("t", "**Planning**", 0, 1))];
        assert!(!same_structure(&before, &after));
        let more = vec![Arc::new(thought("t", "**Planning** the fix", 0, 1))];
        assert!(same_structure(&after, &more));
    }

    /// The view renders prompt, tools, prose for each group. Every streaming
    /// prefix must reproduce arrival order, including system notices, images,
    /// and empty text that gains its first bytes after later items arrive.
    #[test]
    fn interleaved_transcript_groups_render_in_arrival_order() {
        let mut items = vec![
            text("prompt", Role::User, Phase::Final, false),
            text("reasoning", Role::Assistant, Phase::Final, true),
            command("tool1", ToolStatus::Succeeded),
            command("tool2", ToolStatus::Running),
            text("progress", Role::Assistant, Phase::Commentary, false),
            command("tool3", ToolStatus::Succeeded),
            text("notice", Role::System, Phase::Final, false),
            Item {
                id: "image".into(),
                role: Role::Assistant,
                content: ItemContent::Image {
                    path: "/fixture.png".into(),
                    description: "Preview".into(),
                    reference: None,
                },
                started_at: None,
                at: None,
            },
            command("tool4", ToolStatus::Succeeded),
            text("answer", Role::Assistant, Phase::Final, false),
        ];
        let rendered = |items: &[Item]| {
            group(items, &unasked(), plain)
                .into_iter()
                .flat_map(|turn| {
                    turn.prompt
                        .into_iter()
                        .chain(turn.steps.into_iter().map(|placed| placed.index))
                        .chain(turn.prose.into_iter().map(|placed| placed.index))
                })
                .collect::<Vec<_>>()
        };
        for end in 0..=items.len() {
            assert_eq!(rendered(&items[..end]), (0..end).collect::<Vec<_>>());
        }
        let ItemContent::Text { text, .. } = &mut items[4].content else {
            unreachable!()
        };
        text.clear();
        assert_eq!(
            rendered(&items),
            (0..items.len())
                .filter(|index| *index != 4)
                .collect::<Vec<_>>()
        );
        let ItemContent::Text { text, .. } = &mut items[4].content else {
            unreachable!()
        };
        *text = "Progress before tool3".into();
        assert_eq!(rendered(&items), (0..items.len()).collect::<Vec<_>>());
        let turns = group(&items, &unasked(), plain);
        // The thought before the first tool is listed with it, in the
        // prompt's group.
        let tools = turns.iter().find(|turn| steps(turn) == [1, 2, 3]).unwrap();
        assert_eq!(tools.key, "prompt");
        assert!(tools.running);
    }

    #[test]
    fn a_command_without_a_provider_label_falls_back_to_its_first_line() {
        let content = ItemContent::Command {
            label: String::new(),
            command: "git add -A \\\n  && git commit".into(),
            working_directory: String::new(),
            action: CommandAction::Run,
            status: ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(120),
            output: String::new(),
        };
        assert_eq!(step_label(&content), "git add -A \\");
        assert_eq!(step_verb(&content), "Ran");
    }

    #[test]
    fn multiline_shell_labels_do_not_expose_heredoc_payloads() {
        let mut content = command("shell", ToolStatus::Running).content;
        if let ItemContent::Command { label, command, .. } = &mut content {
            *command = "cat > tests.rs <<'EOF'\nprivate payload\nEOF".into();
            *label = command.clone();
        }
        assert_eq!(step_label(&content), "cat > tests.rs <<'EOF'");
    }

    #[test]
    fn exact_targets_that_start_with_verbs_keep_their_bytes() {
        for (action, target, expected) in [
            (
                CommandAction::Read,
                "Read λ notes.md",
                "Read Read λ notes.md",
            ),
            (CommandAction::Search, "Search TODO", "Searched Search TODO"),
            (CommandAction::List, "List *.rs", "Listed List *.rs"),
        ] {
            let content = ItemContent::Command {
                label: target.into(),
                command: target.into(),
                working_directory: "/workspace".into(),
                action,
                status: ToolStatus::Succeeded,
                exit_code: None,
                duration_ms: None,
                output: String::new(),
            };
            assert_eq!(step_label(&content), target);
            let item = Item {
                id: "exact".into(),
                role: Role::Assistant,
                content,
                started_at: None,
                at: None,
            };
            assert_eq!(group(&[item], &unasked(), plain)[0].summary, expected);
        }
    }

    /// A read, a search and a listing say what they did once, whether the
    /// label is the target an adapter writes now or the verb and target a
    /// transcript stored earlier.
    #[test]
    fn a_classified_command_states_its_verb_once() {
        let command = |action, label: &str| ItemContent::Command {
            label: label.into(),
            command: "sed -n 1,20p src/app.rs".into(),
            working_directory: String::new(),
            action,
            status: ToolStatus::Succeeded,
            exit_code: None,
            duration_ms: None,
            output: String::new(),
        };
        for (action, label, row) in [
            (CommandAction::Read, "src/app.rs", "Read src/app.rs"),
            (CommandAction::Read, "Read src/app.rs", "Read src/app.rs"),
            (CommandAction::Search, "TODO in src", "Searched TODO in src"),
            (CommandAction::Search, "Search TODO", "Searched TODO"),
            (CommandAction::List, "**/*.rs", "Listed **/*.rs"),
            (CommandAction::List, "List src", "Listed src"),
            // A shell command's label is the provider's own description,
            // which would repeat the verb; the row names the command.
            (
                CommandAction::Run,
                "Read the logs",
                "Ran sed -n 1,20p src/app.rs",
            ),
            // Only the stored verb is taken off, and never the whole label.
            (CommandAction::Read, "Search.md", "Read Search.md"),
            (CommandAction::Read, "Read ", "Read Read "),
        ] {
            let content = command(action, label);
            assert_eq!(
                format!("{} {}", step_verb(&content), step_label(&content)),
                row,
                "{action:?} {label:?}"
            );
            // A group of one step is summarized as that step's row.
            let items = [Item {
                id: "step".into(),
                role: Role::Assistant,
                content,
                started_at: None,
                at: None,
            }];
            // The strip's one line drops a label's trailing space; a shell
            // command that only printed part of a file read it.
            let summary = if action == CommandAction::Run {
                "Read src/app.rs"
            } else {
                row.trim_end()
            };
            assert_eq!(group(&items, &unasked(), plain)[0].summary, summary);
        }
    }

    /// A shell row names what ran; the provider's description of it is kept
    /// for the detail rather than read as a second verb.
    #[test]
    fn a_described_shell_command_is_named_by_its_command() {
        let run = |label: &str, command: &str| ItemContent::Command {
            label: label.into(),
            command: command.into(),
            working_directory: String::new(),
            action: CommandAction::Run,
            status: ToolStatus::Failed,
            exit_code: Some(101),
            duration_ms: None,
            output: String::new(),
        };
        let described = run("Run tests for module 295", "cargo test --lib module_295");
        assert_eq!(
            format!("{} {}", step_verb(&described), step_label(&described)),
            "Ran cargo test --lib module_295"
        );
        assert_eq!(
            command_description(&described),
            Some("Run tests for module 295")
        );
        // Its first line says what a one-line command does; a script's does not.
        assert_eq!(script_description(&described), None);
        let script = run(
            "Count failures by module",
            "python3 - <<'EOF'\nprint(1)\nEOF",
        );
        assert_eq!(step_label(&script), "python3 - <<'EOF'");
        assert_eq!(
            script_description(&script),
            Some("Count failures by module")
        );
        assert_eq!(script_description(&run("", "python3 - <<'EOF'\nEOF")), None);
        // A label that is the command, or no label, adds nothing.
        assert_eq!(command_description(&run("cargo test", "cargo test")), None);
        assert_eq!(command_description(&run("", "cargo test")), None);
        // Without a command the description is the row.
        let bare = run("Run tests", "");
        assert_eq!(step_label(&bare), "Run tests");
        assert_eq!(command_description(&bare), None);
        let items = [Item {
            id: "step".into(),
            role: Role::Assistant,
            content: described,
            started_at: None,
            at: None,
        }];
        assert_eq!(
            group(&items, &unasked(), plain)[0].summary,
            "Ran cargo test --lib module_295"
        );
    }

    #[test]
    fn a_single_file_change_names_the_path_and_its_kind() {
        let content = ItemContent::Changes {
            changes: vec![FileChange {
                lines: crate::chat::LineOrigin::File,
                path: "src/app.rs".into(),
                kind: ChangeKind::Renamed {
                    from: "src/old.rs".into(),
                },
                diff: String::new(),
            }],
            status: ToolStatus::Succeeded,
        };
        assert_eq!(step_label(&content), "src/app.rs");
        assert_eq!(step_verb(&content), "Renamed");
    }

    /// An edit whose input is still arriving has not said whether it adds or
    /// edits a file, so its row names neither rather than guessing one and
    /// changing its mind.
    #[test]
    fn an_edit_not_yet_described_does_not_guess_its_verb() {
        let content = ItemContent::Changes {
            changes: Vec::new(),
            status: ToolStatus::Running,
        };
        assert_eq!(step_verb(&content), "");
        assert_eq!(step_label(&content), "Preparing an edit");
        // One that ended without describing a change was never being prepared.
        for status in [ToolStatus::Succeeded, ToolStatus::Failed] {
            let content = ItemContent::Changes {
                changes: Vec::new(),
                status,
            };
            assert_ne!(step_label(&content), "Preparing an edit");
            assert_eq!(
                format!("{} {}", step_verb(&content), step_label(&content)),
                if status == ToolStatus::Failed {
                    "Tried to edit a file"
                } else {
                    "Edited a file"
                }
            );
        }
    }

    /// A group still preparing an edit says so, rather than summarizing only
    /// the steps that have finished describing themselves.
    #[test]
    fn a_group_counts_an_edit_still_being_prepared() {
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("c1", ToolStatus::Failed),
            Item {
                id: "e1".into(),
                role: Role::Assistant,
                content: ItemContent::Changes {
                    changes: Vec::new(),
                    status: ToolStatus::Running,
                },
                started_at: None,
                at: None,
            },
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(turns[0].summary, "Preparing an edit, ran a command");
    }

    /// A skill is told as read and context as added, not as tools used.
    #[test]
    fn a_group_reads_skills_and_adds_context_rather_than_using_tools() {
        let tool = |id: &str, name: &str| Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Tool {
                name: name.into(),
                input: String::new(),
                output: String::new(),
                status: ToolStatus::Succeeded,
            },
            started_at: None,
            at: None,
        };
        let summary = |steps: Vec<Item>| {
            let mut items = vec![text("u1", Role::User, Phase::Final, false)];
            items.extend(steps);
            group(&items, &unasked(), plain)[0].summary.clone()
        };
        assert_eq!(
            summary(vec![
                command("c1", ToolStatus::Succeeded),
                tool("s1", "Skill"),
                tool("x1", "Claude context"),
            ]),
            "Ran a command, read a skill, added context"
        );
        assert_eq!(
            summary(vec![
                tool("s1", "Skill"),
                tool("s2", "Skill"),
                tool("t1", "mcp__docs__search"),
                tool("h1", "Hook context"),
                tool("h2", "Hook context"),
            ]),
            "Read 2 skills, used a tool, added context 2 times"
        );
    }

    /// A group of one step names it on one line, bounded, however long the
    /// script it ran: the strip cuts it to the pane and the open row shows
    /// the whole of it.
    #[test]
    fn a_one_step_summary_is_one_bounded_line() {
        let mut item = command("c1", ToolStatus::Succeeded);
        if let ItemContent::Command { command, .. } = &mut item.content {
            *command = format!("cd /tmp; {}\necho second line", "echo x; ".repeat(100));
        }
        let items = vec![text("u1", Role::User, Phase::Final, false), item];
        let summary = &group(&items, &unasked(), plain)[0].summary;
        // The leading `cd` is where it ran, which the row says otherwise.
        assert!(summary.starts_with("Ran echo x; echo x;"), "{summary}");
        assert!(!summary.contains('\n'), "{summary}");
        assert_eq!(summary.chars().count(), SUMMARY_LIMIT, "{summary}");
        assert!(!summary.ends_with('…'));
        // Disclosing the row shows later lines without an injected ellipsis.
        assert_eq!(headline("Ran cat <<EOF\nbody\nEOF".into()), "Ran cat <<EOF");
        assert_eq!(headline("Ran ls".into()), "Ran ls");
    }

    /// A step's verb says how it stands: under way, done, or tried and not
    /// done. A command that failed still ran; a refused one did not.
    #[test]
    fn a_steps_verb_follows_its_status() {
        let ran = |action, status| {
            let mut item = command("c", status);
            if let ItemContent::Command { action: kind, .. } = &mut item.content {
                *kind = action;
            }
            step_verb(&item.content)
        };
        use CommandAction::{Read, Run};
        assert_eq!(ran(Run, ToolStatus::Running), "Running");
        assert_eq!(ran(Run, ToolStatus::Succeeded), "Ran");
        assert_eq!(ran(Run, ToolStatus::Failed), "Ran");
        assert_eq!(ran(Run, ToolStatus::Denied), "Tried to run");
        assert_eq!(ran(Read, ToolStatus::Running), "Reading");
        assert_eq!(ran(Read, ToolStatus::Failed), "Tried to read");
        let edit = |status| ItemContent::Changes {
            changes: vec![FileChange {
                lines: crate::chat::LineOrigin::File,
                path: "a.rs".into(),
                kind: ChangeKind::Updated,
                diff: String::new(),
            }],
            status,
        };
        assert_eq!(step_verb(&edit(ToolStatus::Running)), "Editing");
        assert_eq!(step_verb(&edit(ToolStatus::Succeeded)), "Edited");
        assert_eq!(step_verb(&edit(ToolStatus::Denied)), "Tried to edit");
        // A search reported before its query ends on what it did, not "for".
        let search = |query: &str| ItemContent::WebSearch {
            query: query.into(),
            results: Vec::new(),
        };
        assert_eq!(step_verb(&search(" ")), "Searched the web");
        assert_eq!(step_verb(&search("iced")), "Searched the web for");
    }

    /// Tool rows say what each call did, and the group counts them by what
    /// they did, so neither repeats "Called" on every line. A group of several
    /// files counts them rather than reading "Edited File changes".
    #[test]
    fn tool_rows_say_what_they_did_and_groups_count_them_once() {
        let tool = |id: &str, name: &str, input: &str| Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Tool {
                name: name.into(),
                input: input.into(),
                output: String::new(),
                status: ToolStatus::Succeeded,
            },
            started_at: None,
            at: None,
        };
        let skill = tool("t1", "Skill", r#"{"skill":"writing-copy"}"#);
        let title = Title::of(
            "Skill",
            r#"{"skill":"writing-copy"}"#,
            ToolStatus::Succeeded,
        );
        let (verb, label) = step_title(&skill.content, Some(&title));
        assert_eq!((verb, label.as_ref()), ("Read skill", "writing-copy"));
        // Without its title the row names the tool alone: nothing reads the
        // call's input while drawing it.
        assert_eq!(step_title(&skill.content, None), ("", "Skill".into()));
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            skill,
            tool("t2", "mcp__linear__get_issue", r#"{"id":"ENG-1"}"#),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(turns[0].summary, "Read a skill, used a tool");
        let only = vec![
            text("u1", Role::User, Phase::Final, false),
            tool("t1", "mcp__linear__get_issue", "{}"),
        ];
        assert_eq!(
            group(&only, &unasked(), plain)[0].summary,
            "Used Linear: get issue"
        );
        let change = |path: &str| chat::FileChange {
            lines: crate::chat::LineOrigin::File,
            path: path.into(),
            kind: chat::ChangeKind::Updated,
            diff: String::new(),
        };
        let edits = ItemContent::Changes {
            changes: vec![change("a.rs"), change("b.rs")],
            status: ToolStatus::Succeeded,
        };
        assert_eq!(
            format!("{} {}", step_verb(&edits), step_label(&edits)),
            "Edited 2 files"
        );
    }

    #[test]
    fn a_step_on_one_file_names_it_from_the_working_directory() {
        let edits = |paths: &[&str]| ItemContent::Changes {
            changes: paths
                .iter()
                .map(|path| FileChange {
                    lines: crate::chat::LineOrigin::File,
                    path: (*path).into(),
                    kind: ChangeKind::Updated,
                    diff: String::new(),
                })
                .collect(),
            status: ToolStatus::Succeeded,
        };
        let read = |label: &str, command: &str| ItemContent::Command {
            label: label.into(),
            command: command.into(),
            working_directory: "/work".into(),
            action: CommandAction::Read,
            status: ToolStatus::Succeeded,
            exit_code: None,
            duration_ms: None,
            output: String::new(),
        };
        assert!(names_path(&edits(&["/work/src/a.rs"]), None));
        assert!(!names_path(&edits(&["a.rs", "b.rs"]), None));
        assert!(!names_path(&edits(&[]), None));
        assert!(names_path(&read("/work/a.rs", "/work/a.rs"), None));
        // Codex labels a read with its file, beside the shell command.
        assert!(names_path(&read("src/a.rs", "sed -n 1,80p src/a.rs"), None));
        assert!(names_path(&read("Read a.rs", "cat a.rs"), None));
        assert!(!names_path(&read("", "cat a.rs"), None));
        let tool = ItemContent::Tool {
            name: "Write".into(),
            input: String::new(),
            output: String::new(),
            status: ToolStatus::Succeeded,
        };
        let written = Title::of(
            "Write",
            r#"{"file_path":"/work/a.rs"}"#,
            ToolStatus::Succeeded,
        );
        assert!(names_path(&tool, Some(&written)));
        let searched = Title::of("Grep", r#"{"pattern":"a.rs"}"#, ToolStatus::Succeeded);
        assert!(!names_path(&tool, Some(&searched)));

        let root = std::path::Path::new("/home/user/project");
        assert_eq!(shown_path("/home/user/project/src/a.rs", root), "src/a.rs");
        assert_eq!(
            shown_path(
                "/home/user/project/src/a.rs",
                std::path::Path::new("/home/user/project/")
            ),
            "src/a.rs"
        );
        // A sibling that shares the directory's name as a prefix is outside it.
        assert_eq!(
            shown_path("/home/user/project-two/a.rs", root),
            "/home/user/project-two/a.rs"
        );
        assert_eq!(shown_path("/home/user/project", root), "/home/user/project");
        assert_eq!(shown_path("/etc/hosts", root), "/etc/hosts");
        assert_eq!(shown_path("src/a.rs", root), "src/a.rs");
        // Outside it, a file under the home directory is named from there.
        if let Some(home) = directories::UserDirs::new().map(|dirs| dirs.home_dir().to_owned()) {
            let settings = home.join(".claude/settings.json");
            assert_eq!(
                shown_path(settings.to_str().unwrap(), root),
                "~/.claude/settings.json"
            );
        }
        assert_eq!(
            shown_path("/etc/hosts", std::path::Path::new("/")),
            "/etc/hosts"
        );
        // Repeated separators, `.` and `..` are read as written.
        assert_eq!(
            shown_path("/home/user/project//src/./a.rs", root),
            "src/a.rs"
        );
        assert_eq!(
            shown_path("/home/user/project/../etc/x", root),
            "/home/user/etc/x"
        );
        assert_eq!(shown_path("/home/user/project/src/../a.rs", root), "a.rs");
        // A relative path is the agent's own, shown as it gave it.
        assert_eq!(shown_path("../other/a.rs", root), "../other/a.rs");
    }

    #[test]
    fn a_command_loses_its_directory_only_where_a_path_starts() {
        let root = std::path::Path::new("/home/user/project");
        assert_eq!(
            relative_command("cargo fmt /home/user/project/src/a.rs", root).as_deref(),
            Some("cargo fmt src/a.rs")
        );
        assert_eq!(
            relative_command(
                "cp '/home/user/project/a b' --target=/home/user/project/out",
                root
            )
            .as_deref(),
            Some("cp 'a b' --target=out")
        );
        // Another directory that only ends with it keeps its whole path.
        assert_eq!(
            relative_command("cp /mnt/backup/home/user/project/x y", root),
            None
        );
        // The directory itself, with nothing after it, stays.
        assert_eq!(relative_command("ls /home/user/project/ -la", root), None);
        assert_eq!(relative_command("make", std::path::Path::new("/")), None);
    }

    #[test]
    fn a_command_names_its_directory_only_when_it_ran_elsewhere() {
        let root = std::path::Path::new("/home/user/project");
        assert_eq!(command_caption("", root), "Command");
        assert_eq!(command_caption("/home/user/project", root), "Command");
        assert_eq!(command_caption("/home/user/project/", root), "Command");
        assert_eq!(
            command_caption("/home/user/project/crates/../", root),
            "Command"
        );
        assert_eq!(
            command_caption("/home/user/project/crates/ui", root),
            "crates/ui"
        );
        assert_eq!(
            command_caption("/home/user/project-two", root),
            "/home/user/project-two"
        );
        assert_eq!(command_caption("/tmp", root), "/tmp");
    }

    /// What grouping reads of a conversation that launched agents: each
    /// step's reading, the agent each report came from, and the agents the
    /// provider addresses by something other than the ID they are listed by.
    struct Launches<'c> {
        readings: &'c HashMap<&'static str, Coordinated>,
        reporters: HashMap<&'static str, &'static str>,
        addresses: HashMap<&'static str, &'static str>,
    }

    impl<'c> Presented<'c> for Launches<'c> {
        fn coordinated(&self, item: &Item) -> Option<&'c Coordinated> {
            self.readings.get(item.id.as_str())
        }
        fn listed(&self, address: &str) -> Option<&'c str> {
            self.addresses.get(address).copied()
        }
        fn reported_by(&self, item: &Item) -> Option<&'c str> {
            self.reporters.get(item.id.as_str()).copied()
        }
    }

    /// A launch of one agent in the background, listed as `agent`.
    fn launch(agent: &str) -> Coordinated {
        use crate::chat::coordination::{Coordination, Delegate, Kind, Outcome, Spawn, Text};
        Coordinated::new(Coordination {
            kind: Kind::Spawn(Spawn {
                agents: vec![Delegate {
                    name: String::new(),
                    kind: String::new(),
                    description: "Review".into(),
                    prompt: Text::Inline("Review the change.".into()),
                }],
                ..Spawn::default()
            }),
            outcome: Outcome::default(),
            subagents: vec![agent.to_owned()],
            cli: false,
            sequence: None,
        })
    }

    /// An agent's report on the work it was given.
    fn report(id: &str) -> Item {
        Item {
            id: id.into(),
            role: Role::User,
            content: ItemContent::Delivery {
                kind: chat::DeliveryKind::Report,
                from: String::new(),
                sender: format!("task-{id}"),
                summary: "Agent \"Review\" finished".into(),
                body: "Looks right.".into(),
            },
            started_at: None,
            at: None,
        }
    }

    /// Each helper is one row, where it was started: the report it comes
    /// back with folds into its launch rather than listing it again, and
    /// what the agent says once it has read the report is work of its own.
    /// A report that answers a later message to its agent, comes from an
    /// agent no launch here started, or was what the reader was asked
    /// something after keeps its row.
    #[test]
    fn an_agents_report_folds_into_the_row_that_launched_it() {
        let readings = HashMap::from([
            ("l1", launch("toolu_a")),
            ("l2", launch("toolu_b")),
            ("m1", {
                let mut reading = sent("agent-b", "Check the tests too.")
                    .step()
                    .reading
                    .clone();
                reading.subagents = vec!["agent-b".into()];
                Coordinated::new(reading)
            }),
        ]);
        let presented = || Launches {
            readings: &readings,
            reporters: HashMap::from([("r1", "toolu_a"), ("r2", "toolu_b"), ("r3", "toolu_c")]),
            addresses: HashMap::from([("agent-b", "toolu_b")]),
        };
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("l1", ToolStatus::Succeeded),
            command("l2", ToolStatus::Succeeded),
            text("a1", Role::Assistant, Phase::Final, false),
            report("r1"),
            text("a2", Role::Assistant, Phase::Final, false),
            command("m1", ToolStatus::Succeeded),
            report("r2"),
            report("r3"),
        ];
        let at = |id: &str| items.iter().position(|item| item.id == id).unwrap();
        let drawn = |turns: &[Turn], index: usize| {
            turns.iter().any(|turn| {
                turn.prompt.contains(&index)
                    || turn
                        .work()
                        .chain(&turn.prose)
                        .any(|placed| placed.index == index)
            })
        };
        let turns = group(&items, &unasked(), presented());
        assert!(!drawn(&turns, at("r1")), "{turns:#?}");
        let launched = turns
            .iter()
            .find(|turn| turn.prose.iter().any(|placed| placed.index == at("l1")))
            .unwrap();
        assert_eq!(launched.reports, [(at("l1"), at("r1"))]);
        // What the lead said after reading it is not more of its answer
        // before.
        assert!(
            !launched.prose.iter().any(|placed| placed.index == at("a2")),
            "{turns:#?}"
        );
        assert!(drawn(&turns, at("a2")));
        // Sent more work, the agent's next report answers that message.
        for kept in ["r2", "r3"] {
            assert!(
                turns.iter().any(|turn| turn.prompt.contains(&at(kept))),
                "{kept}: {turns:#?}"
            );
        }
        assert_eq!(
            turns.iter().map(|turn| turn.reports.len()).sum::<usize>(),
            1
        );
        let asked = HashSet::from(["r1".to_owned()]);
        let turns = group(&items, &asked, presented());
        assert!(
            turns.iter().any(|turn| turn.prompt.contains(&at("r1"))),
            "{turns:#?}"
        );
    }

    /// A notice that an agent ended, saying `body` about it.
    fn notice(id: &str, body: &str) -> Item {
        Item {
            content: ItemContent::Delivery {
                kind: chat::DeliveryKind::Notice,
                from: String::new(),
                sender: format!("task-{id}"),
                summary: "Agent \"Review\" finished".into(),
                body: body.into(),
            },
            ..report(id)
        }
    }

    /// That an agent ended, with nothing more to say, is what its row shows,
    /// whether the notice comes before its report or after one it handed
    /// back itself; a notice that says something more, such as that the
    /// agent ended without reporting, keeps its row.
    #[test]
    fn a_notice_that_only_says_an_agent_ended_goes_with_its_row() {
        let readings = HashMap::from([("l1", launch("toolu_a")), ("l2", launch("toolu_b"))]);
        let presented = Launches {
            readings: &readings,
            reporters: HashMap::from([
                ("n1", "toolu_a"),
                ("r1", "toolu_a"),
                ("n2", "toolu_a"),
                ("n3", "toolu_b"),
                ("n4", "toolu_c"),
            ]),
            addresses: HashMap::new(),
        };
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("l1", ToolStatus::Succeeded),
            command("l2", ToolStatus::Succeeded),
            text("a1", Role::Assistant, Phase::Final, false),
            notice("n1", ""),
            report("r1"),
            notice("n2", ""),
            notice("n3", "The subagent ended without delivering a report"),
            notice("n4", ""),
        ];
        let at = |id: &str| items.iter().position(|item| item.id == id).unwrap();
        let drawn = |turns: &[Turn], index: usize| {
            turns.iter().any(|turn| {
                turn.prompt.contains(&index)
                    || turn
                        .work()
                        .chain(&turn.prose)
                        .any(|placed| placed.index == index)
            })
        };
        let turns = group(&items, &unasked(), presented);
        for gone in ["n1", "r1", "n2"] {
            assert!(!drawn(&turns, at(gone)), "{gone}: {turns:#?}");
        }
        for kept in ["n3", "n4"] {
            assert!(drawn(&turns, at(kept)), "{kept}: {turns:#?}");
        }
        assert_eq!(
            turns
                .iter()
                .flat_map(|turn| turn.reports.iter().copied())
                .collect::<Vec<_>>(),
            [(at("l1"), at("r1"))]
        );
    }

    /// A message sent with a provider's own tool, as the step's reading
    /// gives it: to `to`, saying `body`, queued for that agent.
    fn sent(to: &str, body: &str) -> Coordinated {
        use crate::chat::coordination::{
            Coordination, Delivery, Kind, Outbound, OutboundKind, Outcome, Text,
        };
        Coordinated::new(Coordination {
            kind: Kind::Message(Outbound {
                kind: OutboundKind::Send,
                to: to.into(),
                body: Text::Inline(body.into()),
                summary: String::new(),
                waits: false,
            }),
            outcome: Outcome {
                delivery: Some(Delivery::Queued),
                ..Outcome::default()
            },
            subagents: Vec::new(),
            cli: false,
            sequence: None,
        })
    }

    /// Messages one after another fold into a group of their own, which
    /// names the first, as the steps between two stretches of prose do. A
    /// step between two runs keeps them apart, in the order they were sent.
    #[test]
    fn consecutive_messages_fold_into_their_own_group() {
        const FYI: &str = "FYI: main's ui lane is broken.";
        let readings: std::collections::HashMap<&str, Coordinated> = [
            ("m1", sent("fix-switcher", FYI)),
            ("m2", sent("main", FYI)),
            ("m3", sent("perf-ui", FYI)),
            ("m4", sent("fix-switcher", "Rebase over #3646.")),
            ("m5", sent("main", "Merged.")),
        ]
        .into_iter()
        .collect();
        let coordinated = |item: &Item| readings.get(item.id.as_str());
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("c1", ToolStatus::Succeeded),
            command("m1", ToolStatus::Succeeded),
            command("m2", ToolStatus::Succeeded),
            command("m3", ToolStatus::Failed),
            command("c2", ToolStatus::Succeeded),
            command("m4", ToolStatus::Succeeded),
            command("m5", ToolStatus::Succeeded),
            text("a1", Role::Assistant, Phase::Final, false),
        ];
        let turns = group(&items, &unasked(), coordinated);
        let shape: Vec<_> = turns
            .iter()
            .map(|turn| (turn.key.as_str(), turn.messages, steps(turn), slots(turn)))
            .collect();
        assert_eq!(
            shape,
            [
                ("u1", false, vec![1], vec![]),
                ("m1", true, vec![2, 3, 4], vec![]),
                ("c2", false, vec![5], vec![]),
                ("m4", true, vec![6, 7], vec![(8, Slot::Prose)]),
            ]
        );
        // The same words to each agent are one message said to all of
        // them; what did not go leads how they stand.
        assert_eq!(
            turns[1].summary,
            format!("Messaged 2 of 3 agents: {FYI} · not sent to perf-ui · 2 queued")
        );
        assert_eq!(
            turns[1].glyph(),
            Some(Status::PartlyFailed),
            "one message not sent among three is a partial failure; the folded \
             message row draws its own state from the run, not this mark"
        );
        // Different words are told apart by whom they went to.
        assert_eq!(
            turns[3].summary,
            "Sent 2 messages to fix-switcher, main · Queued"
        );
    }

    /// One message alone stays the card it is, and so do messages that
    /// something drawn between keeps apart.
    #[test]
    fn a_message_alone_stays_a_card() {
        let (first, second) = (sent("main", "one"), sent("perf-ui", "two"));
        let coordinated = |item: &Item| match item.id.as_str() {
            "m1" => Some(&first),
            "m2" => Some(&second),
            _ => None,
        };
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("m1", ToolStatus::Succeeded),
            text("n1", Role::Assistant, Phase::Commentary, false),
            command("m2", ToolStatus::Succeeded),
            text("a1", Role::Assistant, Phase::Final, false),
        ];
        let turns = group(&items, &unasked(), coordinated);
        assert_eq!(turns.len(), 1);
        assert!(!turns[0].messages);
        assert_eq!(
            slots(&turns[0]),
            [
                (1, Slot::Card),
                (2, Slot::Commentary),
                (3, Slot::Card),
                (4, Slot::Prose)
            ]
        );
    }

    /// Messages one command sent together are a run of messages by
    /// themselves, as the same messages sent one call at a time are, and a
    /// message sent after them joins it.
    #[test]
    fn messages_one_command_sent_are_a_run_of_their_own() {
        let both = Coordinated::of(vec![
            sent("main", "Rebase.").step().reading.clone(),
            sent("perf-ui", "Rebase too.").step().reading.clone(),
        ]);
        let after = sent("docs", "Done.");
        let coordinated = |item: &Item| match item.id.as_str() {
            "m1" => Some(&both),
            "m2" => Some(&after),
            _ => None,
        };
        let alone = vec![
            text("u1", Role::User, Phase::Final, false),
            text("n1", Role::Assistant, Phase::Commentary, false),
            command("m1", ToolStatus::Succeeded),
            text("a1", Role::Assistant, Phase::Final, false),
        ];
        let turns = group(&alone, &unasked(), coordinated);
        let shape: Vec<_> = turns
            .iter()
            .map(|turn| (turn.key.as_str(), turn.messages, steps(turn), slots(turn)))
            .collect();
        assert_eq!(
            shape,
            [
                ("u1", false, vec![], vec![(1, Slot::Commentary)]),
                ("m1", true, vec![2], vec![(3, Slot::Prose)]),
            ]
        );
        assert_eq!(
            turns[1].summary,
            "Sent 2 messages to main, perf-ui · Queued"
        );
        let joined = vec![
            text("u1", Role::User, Phase::Final, false),
            command("m1", ToolStatus::Succeeded),
            command("m2", ToolStatus::Succeeded),
        ];
        let turns = group(&joined, &unasked(), coordinated);
        assert_eq!(
            turns.len(),
            2,
            "{:?}",
            turns.iter().map(|turn| &turn.summary).collect::<Vec<_>>()
        );
        assert!(turns[1].messages);
        assert_eq!(steps(&turns[1]), [1, 2]);
        assert_eq!(
            turns[1].summary,
            "Sent 3 messages to main, perf-ui, docs · Queued"
        );
    }

    /// A message that opened its group becomes the group of messages it
    /// starts, keyed by it as it was, and a message still sending keeps that
    /// group working without taking the activity indicator, which its row
    /// states in words.
    #[test]
    fn a_run_of_messages_opened_by_its_first_keeps_its_key() {
        let (first, second) = (sent("main", "same"), sent("perf-ui", "same"));
        let coordinated = |item: &Item| match item.id.as_str() {
            "m1" => Some(&first),
            "m2" => Some(&second),
            _ => None,
        };
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            text("a1", Role::Assistant, Phase::Final, false),
            command("m1", ToolStatus::Succeeded),
            command("m2", ToolStatus::Running),
        ];
        let turns = group(&items, &unasked(), coordinated);
        assert_eq!(turns.len(), 2);
        assert_eq!(slots(&turns[0]), [(1, Slot::Prose)]);
        assert_eq!(
            (turns[1].key.as_str(), turns[1].messages, steps(&turns[1])),
            ("m1", true, vec![2, 3])
        );
        assert!(turns[1].running);
        assert!(!turns[1].newest_running);
        assert_eq!(
            turns[1].summary,
            "Messaged 2 agents: same · 1 sending · 1 queued"
        );
    }

    /// Messages are one said to several only when the whole of each is the
    /// same: a long one that differs past what a row shows is not.
    #[test]
    fn messages_that_differ_past_a_rows_reach_are_not_one() {
        let opening = "Main's ui lane is broken. ".repeat(20);
        let (first, second) = (
            sent("docs-review", &format!("{opening}Rebase first.")),
            sent("perf-audit", &format!("{opening}Wait for review.")),
        );
        let coordinated = |item: &Item| match item.id.as_str() {
            "m1" => Some(&first),
            "m2" => Some(&second),
            _ => None,
        };
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("m1", ToolStatus::Succeeded),
            command("m2", ToolStatus::Succeeded),
        ];
        let turns = group(&items, &unasked(), coordinated);
        assert_eq!(
            turns[1].summary,
            "Sent 2 messages to docs-review, perf-audit · Queued"
        );
    }

    /// The same words sent to one agent again, as a retry is, still say
    /// whom they went to.
    #[test]
    fn a_message_sent_again_names_its_agent() {
        let (first, second) = (sent("main", "Rebase first."), sent("main", "Rebase first."));
        let coordinated = |item: &Item| match item.id.as_str() {
            "m1" => Some(&first),
            "m2" => Some(&second),
            _ => None,
        };
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("m1", ToolStatus::Succeeded),
            command("m2", ToolStatus::Succeeded),
        ];
        let turns = group(&items, &unasked(), coordinated);
        assert_eq!(
            turns[1].summary,
            "Sent 2 messages to main: Rebase first. · Queued"
        );
    }

    /// A send that failed is known by the name it was given and its retry
    /// by the agent it reached; one agent sent the words twice is not two.
    #[test]
    fn a_failed_message_and_its_retry_are_to_one_agent() {
        let pinned = |message: Coordinated, agent: &str| {
            let mut reading = message.step().reading.clone();
            reading.subagents = vec![agent.to_owned()];
            Coordinated::new(reading)
        };
        let (first, second) = (
            pinned(sent("main", "Rebase first."), "main"),
            pinned(sent("main", "Rebase first."), "a0aac0bb3f21"),
        );
        let coordinated = |item: &Item| match item.id.as_str() {
            "m1" => Some(&first),
            "m2" => Some(&second),
            _ => None,
        };
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("m1", ToolStatus::Failed),
            command("m2", ToolStatus::Succeeded),
        ];
        let turns = group(&items, &unasked(), coordinated);
        assert_eq!(
            turns[1].summary,
            "Sent 1 of 2 messages to main: Rebase first. · not sent to main · 1 queued"
        );
    }

    /// Agents this conversation does not list, each addressed by its own
    /// ID, are as many agents as messages, whatever the rows call them.
    #[test]
    fn agents_known_only_by_id_are_each_their_own() {
        let readings: std::collections::HashMap<&str, Coordinated> = [
            ("m1", sent("019a3c2e", "Rebase first.")),
            ("m2", sent("019a7f10", "Rebase first.")),
            ("m3", sent("019b0d44", "Wait for review.")),
            ("m4", sent("019b5e91", "Merged.")),
        ]
        .into_iter()
        .map(|(id, message)| {
            let mut reading = message.step().reading.clone();
            if let crate::chat::coordination::Kind::Message(outbound) = &reading.kind {
                reading.subagents = vec![outbound.to.clone()];
            }
            (id, Coordinated::new(reading))
        })
        .collect();
        let coordinated = |item: &Item| readings.get(item.id.as_str());
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("m1", ToolStatus::Succeeded),
            command("m2", ToolStatus::Succeeded),
            command("c1", ToolStatus::Succeeded),
            command("m3", ToolStatus::Succeeded),
            command("m4", ToolStatus::Succeeded),
        ];
        let turns = group(&items, &unasked(), coordinated);
        assert!(
            turns[1]
                .summary
                .starts_with("Messaged 2 agents: Rebase first."),
            "{}",
            turns[1].summary
        );
        assert!(
            turns[3].summary.starts_with("Sent 2 messages to 2 agents"),
            "{}",
            turns[3].summary
        );
    }

    /// A `cagents` send that failed names only what it was given; its
    /// retry also the session it reached, which is the same agent.
    #[test]
    fn a_failed_cli_message_and_its_retry_are_to_one_agent() {
        use crate::chat::coordination::{Arrival, Receipt};
        let cli = |receipt: Option<Receipt>| {
            let mut reading = sent("95fcd1b9", "Rebase first.").step().reading.clone();
            reading.cli = true;
            reading.outcome.delivery = None;
            reading.outcome.receipt = receipt;
            Coordinated::new(reading)
        };
        let (first, second) = (
            cli(None),
            cli(Some(Receipt {
                message: "4c1e".into(),
                recipient: "session 95fcd1b9 \"Fix the sidebar\"".into(),
                arrival: Arrival::WhenIdle,
            })),
        );
        let coordinated = |item: &Item| match item.id.as_str() {
            "m1" => Some(&first),
            "m2" => Some(&second),
            _ => None,
        };
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("m1", ToolStatus::Failed),
            command("m2", ToolStatus::Succeeded),
        ];
        let turns = group(&items, &unasked(), coordinated);
        assert!(
            turns[1]
                .summary
                .starts_with(
                    "Sent 1 of 2 messages to Fix the sidebar: Rebase first. · not sent to Fix the sidebar"
                ),
            "{}",
            turns[1].summary
        );
    }

    /// Sessions that share a title, as new channels do, are told apart by
    /// their IDs.
    #[test]
    fn sessions_sharing_a_title_are_each_their_own() {
        use crate::chat::coordination::{Arrival, Receipt};
        let cli = |session: &str| {
            let mut reading = sent(session, "Rebase.").step().reading.clone();
            reading.cli = true;
            reading.outcome.delivery = None;
            reading.outcome.receipt = Some(Receipt {
                message: "4c1e".into(),
                recipient: format!("session {session} \"New channel\""),
                arrival: Arrival::WhenIdle,
            });
            Coordinated::new(reading)
        };
        let (first, second) = (cli("aaaa1111"), cli("bbbb2222"));
        let coordinated = |item: &Item| match item.id.as_str() {
            "m1" => Some(&first),
            "m2" => Some(&second),
            _ => None,
        };
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("m1", ToolStatus::Succeeded),
            command("m2", ToolStatus::Succeeded),
        ];
        let turns = group(&items, &unasked(), coordinated);
        assert!(
            turns[1].summary.starts_with("Messaged 2 agents: Rebase."),
            "{}",
            turns[1].summary
        );
    }

    /// The first message of a run leaves the group it was drawn in, and
    /// takes its time with it: the steps before it are measured as they
    /// were.
    #[test]
    fn a_message_that_leaves_for_its_run_takes_its_time() {
        let (first, second) = (sent("docs-review", "same"), sent("perf-audit", "same"));
        let coordinated = |item: &Item| match item.id.as_str() {
            "m1" => Some(&first),
            "m2" => Some(&second),
            _ => None,
        };
        let mut tool = command("c1", ToolStatus::Succeeded);
        tool.started_at = Some(1_000);
        tool.at = Some(2_000);
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            tool,
            stamped(command("m1", ToolStatus::Succeeded), 30_000),
            stamped(command("m2", ToolStatus::Succeeded), 31_000),
        ];
        let turns = group(&items, &unasked(), coordinated);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].working_for(90_000), Some(1_000));
        assert_eq!(turns[1].working_for(90_000), Some(1_000));
        // Hidden thinking between the messages goes with them too.
        let mut items = items;
        items.insert(3, thought("t", "", 30_000, 40_000));
        items[4].at = Some(41_000);
        let turns = group(&items, &unasked(), coordinated);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].working_for(90_000), Some(1_000));
        assert_eq!(turns[1].working_for(90_000), Some(11_000));
    }

    /// A message to every teammate reaches more agents than the run can
    /// count, and one to several agents reaches each of them.
    #[test]
    fn a_run_counts_the_agents_its_messages_reached() {
        let several = |message: Coordinated, agents: &[&str]| {
            let mut reading = message.step().reading.clone();
            reading.subagents = agents.iter().map(|agent| (*agent).to_owned()).collect();
            Coordinated::new(reading)
        };
        let readings: std::collections::HashMap<&str, Coordinated> = [
            ("m1", sent("*", "Main is green.")),
            ("m2", sent("docs-review", "Main is green.")),
            (
                "m3",
                several(sent("ui", "Rebase."), &["ui-tests", "packaging"]),
            ),
            ("m4", sent("triage", "Rebase.")),
        ]
        .into_iter()
        .collect();
        let coordinated = |item: &Item| readings.get(item.id.as_str());
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("m1", ToolStatus::Succeeded),
            command("m2", ToolStatus::Succeeded),
            command("c1", ToolStatus::Succeeded),
            command("m3", ToolStatus::Succeeded),
            command("m4", ToolStatus::Failed),
        ];
        let turns = group(&items, &unasked(), coordinated);
        assert_eq!(
            turns[1].summary,
            "Sent 2 messages to every teammate, docs-review: Main is green. · Queued"
        );
        assert!(
            turns[3]
                .summary
                .starts_with("Messaged 2 of 3 agents: Rebase."),
            "{}",
            turns[3].summary
        );
        // The tooltip says how each went.
        let run = MessageRun::of(
            turns[3].steps.iter().map(|placed| {
                let item = &items[placed.index];
                (item, coordinated(item).expect("a message").step())
            }),
            &|_| None,
        )
        .expect("a run of messages");
        let tip = run.tip();
        assert_eq!(tip.title(), "Messaged 2 of 3 agents");
        let row = |label: &str| {
            tip.detail_rows()
                .iter()
                .find(|row| row.label() == label)
                .unwrap_or_else(|| panic!("{label}: {}", tip.plain()))
        };
        assert_eq!(row("triage").value(), "Not sent");
        assert_eq!(row("triage").tone(), crate::interaction::TipTone::Warning);
        // A reason that opens with its state says it once.
        let queued = row("ui-tests, packaging");
        assert_eq!(queued.value(), "Queued");
        assert!(
            queued
                .detail_text()
                .is_some_and(|detail| detail.starts_with("for ")),
            "{}",
            tip.plain()
        );
        assert_eq!(tip.notes().last(), Some("Rebase."));
    }
}
