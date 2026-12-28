//! Drawing what an agent did to work with other agents, or with the person.
//!
//! A message one agent sends another, and an agent one starts, is routine
//! activity, so each is one row of the step list, drawn as every other
//! step's row is: "Message to Relocate the repo: The repo is now at…", how
//! it went beside its time, and the disclosure arrow. Pressed, it opens
//! under itself to how it went, the message in full and what came back, with
//! the way into the agent it reached; the command or tool call behind it,
//! which repeats the message and names what it reached by IDs, stays folded
//! beneath until asked for. Its context menu copies the message and opens
//! the agent too. What the agent did is in its
//! transcript. Every other coordinating step stays one line of the step
//! strip, but says what it did - "Waited for reviewer" - rather than
//! reprinting the command that did it.
//!
//! A plan Claude proposed is a row too: its title and how the person
//! answered it, or that it waits for them, opening to the plan and what was
//! asked to change, in place of the call that carried them.

use super::*;
use crate::agent_execution::State;
use crate::chat::ToolStatus;
use crate::chat::coordination::{
    Act, Arrival, Artifact, Coordination, Delivery, Kind, Outbound, OutboundKind, Plan, PlanAnswer,
    Progress, Run, Spawn, Text,
};

#[cfg(test)]
thread_local! { static PREPARATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
#[cfg(test)]
pub(super) fn preparations() -> usize {
    PREPARATIONS.with(std::cell::Cell::get)
}
/// Send payload formed by the admitted parser worker, including every rich
/// part and its immutable publication graph. UI owners transfer it intact on
/// eviction, so canonical parser and recognition metadata also retire off UI.
///
/// An item's coordination is one step for each thing it did: one for a tool
/// call, and one for each `cagents` invocation of a shell command that ran
/// several, in the order they ran.
pub(super) struct Prepared {
    steps: Vec<Step>,
    documents: Vec<prose_document::Data>,
    #[cfg(test)]
    pub(super) created_on: std::thread::ThreadId,
    #[cfg(test)]
    disposed: Option<std::sync::mpsc::Sender<std::thread::ThreadId>>,
}

/// One coordinating step of an item, with the Markdown it carries parsed.
pub(super) struct Step {
    pub(super) reading: Coordination,
    prompts: Vec<Option<markdown::Content>>,
    brief: Option<markdown::Content>,
    answers: Vec<markdown::Content>,
    /// What a step drawn as one row says, read once here rather than on
    /// every view.
    pub(super) plain: Plain,
    /// Its place among its item's steps, where there are several.
    pub(super) place: Option<usize>,
}

impl Step {
    fn prepare(
        reading: Coordination,
        place: Option<usize>,
        labels: &Arc<super::pull_request_links::Labels>,
        cancelled: &AtomicBool,
    ) -> Result<Self, String> {
        let check = || {
            if cancelled.load(Ordering::Relaxed) {
                Err("Message loading was cancelled.".to_owned())
            } else {
                Ok(())
            }
        };
        check()?;
        let parse = |text: &str| {
            check()?;
            Ok(markdown::Content::parse_labelled(text, labels.clone()))
        };
        let inline = |text: &Text| text.inline().map(parse).transpose();
        // A step drawn as one row reads its text plain, in the row and its
        // tooltip, and formatted in its open detail.
        let plain = if reading.is_card() {
            check()?;
            Plain::of(&reading)
        } else {
            Plain::default()
        };
        let prompts = match &reading.kind {
            Kind::Message(message) => vec![inline(&message.body)?],
            Kind::Spawn(spawn) => spawn
                .agents
                .iter()
                .map(|agent| inline(&agent.prompt))
                .collect::<Result<Vec<_>, String>>()?,
            Kind::Plan(plan) if !plan.text.trim().is_empty() => vec![Some(parse(&plan.text)?)],
            Kind::Plan(_) | Kind::Artifact(_) | Kind::Act(_) => Vec::new(),
        };
        let brief = match &reading.kind {
            Kind::Spawn(spawn) if !spawn.brief.trim().is_empty() => Some(parse(&spawn.brief)?),
            _ => None,
        };
        let mut answers: Vec<markdown::Content> = reading
            .outcome
            .messages
            .iter()
            .map(|message| parse(&message.body))
            .collect::<Result<Vec<_>, String>>()?;
        if let Some(run) = &reading.outcome.run
            && !run.result.is_empty()
        {
            answers.push(parse(&run.result)?);
        }
        if let Kind::Plan(Plan {
            answer: Some(PlanAnswer::KeptPlanning(feedback)),
            ..
        }) = &reading.kind
            && !feedback.is_empty()
        {
            // Written in a box several lines tall, so each line stays one.
            answers.push(parse(&feedback.replace('\n', "  \n"))?);
        }
        let mut step = Self {
            reading,
            prompts,
            brief,
            answers,
            plain,
            place,
        };
        for content in step
            .brief
            .iter_mut()
            .chain(step.prompts.iter_mut().flatten())
            .chain(&mut step.answers)
        {
            content.discard_continuation();
            preparation::prime_plain(content.iter(), cancelled)?;
        }
        Ok(step)
    }

    /// The pull requests the texts this step parses link to or mention.
    fn links(&self) -> impl Iterator<Item = super::pull_request_links::Named> + '_ {
        let reading = &self.reading;
        let prompts: Vec<&str> = match &reading.kind {
            Kind::Message(message) => message.body.inline().into_iter().collect(),
            Kind::Spawn(spawn) => std::iter::once(spawn.brief.as_str())
                .chain(
                    spawn
                        .agents
                        .iter()
                        .filter_map(|agent| agent.prompt.inline()),
                )
                .collect(),
            Kind::Plan(plan) => vec![plan.text.as_str()],
            Kind::Artifact(_) | Kind::Act(_) => Vec::new(),
        };
        prompts
            .into_iter()
            .chain(
                reading
                    .outcome
                    .messages
                    .iter()
                    .map(|message| message.body.as_str()),
            )
            .chain(reading.outcome.run.iter().map(|run| run.result.as_str()))
            .flat_map(super::pull_request_links::named)
    }

    /// Every piece of Markdown the step holds, in the order its open detail
    /// draws them. A piece's place among its item's is how whatever draws or
    /// selects it names it.
    pub(super) fn contents(&self) -> impl Iterator<Item = &markdown::Content> {
        self.brief
            .iter()
            .chain(self.prompts.iter().flatten())
            .chain(&self.answers)
    }

    /// The step's [`Self::contents`], each with whether `item`'s open detail
    /// draws it, in a `card` or as another item's does.
    pub(super) fn drawn_contents(
        &self,
        item: &chat::Item,
        card: bool,
    ) -> impl Iterator<Item = (&markdown::Content, bool)> {
        let left_out = self
            .run_result()
            .filter(|_| !draws_result(item, &self.reading, card));
        self.contents().map(move |content| {
            let drawn = left_out.is_none_or(|left_out| !std::ptr::eq(left_out, content));
            (content, drawn)
        })
    }

    /// What the run the step started or waited on came back with, which
    /// follows the messages among its answers.
    fn run_result(&self) -> Option<&markdown::Content> {
        let outcome = &self.reading.outcome;
        outcome.run.as_ref().filter(|run| !run.result.is_empty())?;
        self.answers.get(outcome.messages.len())
    }

    /// The name that keeps one of the step's folds, such as `body`, apart
    /// from its item's other steps'.
    pub(super) fn part(&self, name: &str) -> String {
        step_part(self.place, name)
    }

    pub(super) fn is_card(&self) -> bool {
        self.reading.is_card()
    }

    /// Whether the step is a message to another agent, which folds with the
    /// messages beside it.
    pub(super) fn is_message(&self) -> bool {
        matches!(self.reading.kind, Kind::Message(_))
    }

    /// The saved page whose preview this step's card draws.
    pub(super) fn shown_page(&self) -> Option<&crate::artifact::Shown> {
        match (&self.reading.kind, &self.reading.outcome.artifact) {
            (Kind::Artifact(_), Some(shown)) => Some(shown),
            _ => None,
        }
    }

    /// What copying the step's row takes: the message, or the prompt.
    pub(super) fn copy_text(&self) -> Option<String> {
        match &self.reading.kind {
            Kind::Message(message) => message.body.inline().map(str::to_owned),
            Kind::Spawn(spawn) => {
                let prompts: Vec<&str> = spawn
                    .agents
                    .iter()
                    .filter_map(|agent| agent.prompt.inline())
                    .collect();
                (!prompts.is_empty()).then(|| prompts.join("\n\n"))
            }
            Kind::Plan(plan) => (!plan.text.trim().is_empty()).then(|| plan.text.clone()),
            Kind::Artifact(artifact) => Some(
                self.reading
                    .outcome
                    .artifact
                    .as_ref()
                    .map_or_else(|| artifact.given_title(), |shown| shown.title.clone()),
            ),
            Kind::Act(_) => None,
        }
    }

    /// The step's glyph, where it is not the one its item's kind has.
    pub(super) fn glyph(&self) -> Option<Icon> {
        Some(match &self.reading.kind {
            Kind::Message(_) => Icon::Send,
            Kind::Spawn(_) => Icon::Agent,
            Kind::Plan(_) => Icon::List,
            Kind::Artifact(_) => Icon::Browser,
            Kind::Act(Act::Inbox { .. }) => Icon::Chat,
            Kind::Act(Act::Linear { .. }) => Icon::Comment,
            Kind::Act(Act::Sessions | Act::Whoami | Act::Agents) => Icon::Users,
            Kind::Act(Act::Stop { .. } | Act::Output { .. } | Act::Cli(_)) => return None,
            Kind::Act(_) => Icon::Agent,
        })
    }

    /// The step's verb and what it acted on, `listed` naming an agent this
    /// conversation lists, by its listed ID or its provider's address for it.
    pub(super) fn line(&self, listed: &dyn Fn(&str) -> Option<String>) -> (String, String) {
        let reading = &self.reading;
        let names = |agents: &[String]| agents_phrase(agents, listed);
        let name = |agent: &String| names(std::slice::from_ref(agent));
        let (verb, label): (&str, String) = match &reading.kind {
            Kind::Message(message) => (
                message_verb(message.kind),
                recipient(message, reading, listed).plain(),
            ),
            // The started agent goes by its tab's name once it has one.
            Kind::Spawn(spawn) => (
                "Started",
                match self.reading.subagents.as_slice() {
                    [id] => listed(id),
                    _ => None,
                }
                .unwrap_or_else(|| started(spawn)),
            ),
            // The plan's title is the row's name; a summary needs only this.
            Kind::Plan(_) => (PLAN_VERB, String::new()),
            Kind::Artifact(artifact) => (
                ARTIFACT_VERB,
                self.reading
                    .outcome
                    .artifact
                    .as_ref()
                    .map_or_else(|| artifact.given_title(), |shown| shown.title.clone()),
            ),
            Kind::Act(act) => match act {
                Act::Sessions => ("Listed", "live chats".into()),
                Act::Whoami => ("Looked up", "this session".into()),
                Act::Inbox { waits: false } => ("Checked", "the inbox".into()),
                Act::Inbox { waits: true } => ("Waited for", "a message".into()),
                Act::Agents => ("Listed", "its agents".into()),
                Act::Status { agents } => ("Checked on", names(agents)),
                // Codex names the agents waited on only once the wait ends.
                Act::Wait { agents } if agents.is_empty() => ("Waited for", "agents".into()),
                Act::Wait { agents } => ("Waited for", names(agents)),
                Act::Requests { agent: Some(agent) } => {
                    ("Read what", format!("{} is asking", name(agent)))
                }
                Act::Requests { agent: None } => ("Read what", "agents are asking".into()),
                Act::Answer {
                    agent,
                    request: _,
                    action,
                } => (
                    "Answered",
                    format!("{}'s request with {action}", name(agent)),
                ),
                Act::Interrupt { agent } => ("Interrupted", name(agent)),
                Act::Close { agents } => ("Closed", names(agents)),
                Act::Resume { agents } => ("Resumed", names(agents)),
                // A task is an agent where this conversation lists one by it,
                // and otherwise a shell, whose ID says nothing to a reader.
                Act::Stop { task } => (
                    "Stopped",
                    listed(task).unwrap_or_else(|| "a background task".into()),
                ),
                Act::Output { task } => (
                    "Read the output of",
                    listed(task).unwrap_or_else(|| "a background task".into()),
                ),
                Act::Linear { verb, subject } => (verb, subject.clone()),
                Act::Cli(path) => ("Ran", format!("cagents {path}").trim_end().to_owned()),
            },
        };
        (verb.to_owned(), label)
    }

    /// The step's line as one string, `listed` naming the agents this
    /// conversation lists.
    pub(super) fn summary_naming(&self, listed: &dyn Fn(&str) -> Option<String>) -> String {
        let (verb, label) = self.line(listed);
        if label.is_empty() {
            verb
        } else {
            format!("{verb} {label}")
        }
    }
}

/// The name that keeps the fold `name` of the step at `place` among its
/// item's steps apart from theirs, as `2/body`; an item's only step keeps
/// the plain name.
pub(super) fn step_part(place: Option<usize>, name: &str) -> String {
    match place {
        Some(place) => format!("{place}/{name}"),
        None => name.to_owned(),
    }
}

/// The part of an item that took several steps which one step's open
/// detail is, as `1/open`: each of them opens on its own.
pub(super) const OPEN_PART: &str = "open";

/// Whether `part` names an individual step's open detail on a multi-step card
/// (`"{place}/open"`).
pub(super) fn is_step_open_part(part: &str) -> bool {
    part.strip_suffix(OPEN_PART)
        .and_then(|prefix| prefix.strip_suffix('/'))
        .is_some_and(|place| !place.is_empty() && place.bytes().all(|byte| byte.is_ascii_digit()))
}

/// The part of a card that its tool call or command, folded beneath its
/// steps' details, is.
pub(super) const CALL_PART: &str = "call";

/// What opens or closes the detail of the step at `place` of the item
/// `row`: the item, where it is its only step, and otherwise that step's.
fn step_toggle(target: Target, row: RowTarget, place: Option<usize>) -> Action {
    match place {
        None => Action::Toggle(target, row),
        Some(_) => Action::Unfold(target, row, step_part(place, OPEN_PART)),
    }
}

impl Prepared {
    /// The pull requests the texts this card parses link to or mention.
    pub(super) fn links(&self) -> Vec<super::pull_request_links::Named> {
        self.steps.iter().flat_map(Step::links).collect()
    }

    /// `readings`, an item's steps in order, with their Markdown parsed.
    /// `None` for an item that did nothing to coordinate.
    pub(super) fn prepare(
        readings: Vec<Coordination>,
        labels: &Arc<super::pull_request_links::Labels>,
        cancelled: &AtomicBool,
    ) -> Result<Option<Self>, String> {
        if readings.is_empty() {
            return Ok(None);
        }
        #[cfg(test)]
        PREPARATIONS.with(|count| count.set(count.get() + 1));
        let several = readings.len() > 1;
        let steps = readings
            .into_iter()
            .enumerate()
            .map(|(place, reading)| {
                Step::prepare(reading, several.then_some(place), labels, cancelled)
            })
            .collect::<Result<Vec<_>, String>>()?;
        let mut prepared = Self {
            steps,
            documents: vec![],
            #[cfg(test)]
            created_on: std::thread::current().id(),
            #[cfg(test)]
            disposed: None,
        };
        prepared.documents = prepared
            .contents()
            .map(|content| {
                if cancelled.load(Ordering::Relaxed) {
                    return Err("Message loading was cancelled.".to_owned());
                }
                Ok(prose_document::Data::snapshot(content))
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Some(prepared))
    }
    #[cfg(test)]
    pub(super) fn new(reading: Coordination) -> Self {
        Self::of(vec![reading])
    }
    #[cfg(test)]
    pub(super) fn of(readings: Vec<Coordination>) -> Self {
        Self::prepare(readings, &Arc::default(), &AtomicBool::new(false))
            .unwrap()
            .expect("a step")
    }
    /// The item's steps, in the order it took them.
    pub(super) fn steps(&self) -> &[Step] {
        &self.steps
    }
    /// Every piece of Markdown the item's steps draw, in order.
    pub(super) fn contents(&self) -> impl Iterator<Item = &markdown::Content> {
        self.steps.iter().flat_map(Step::contents)
    }
    #[cfg(test)]
    pub(super) fn watch_disposal(
        &mut self,
        sender: std::sync::mpsc::Sender<std::thread::ThreadId>,
    ) {
        self.disposed = Some(sender);
    }
}
impl Drop for Prepared {
    fn drop(&mut self) {
        // Raw Send graphs drop inside one existing reclaimer batch. UI owners
        // transfer this complete payload; no recursive retirement is queued.
        drop(std::mem::take(&mut self.steps));
        drop(std::mem::take(&mut self.documents));
        #[cfg(test)]
        if let Some(disposed) = self.disposed.take() {
            let _ = disposed.send(std::thread::current().id());
        }
    }
}
pub(super) struct Coordinated {
    prepared: Option<Prepared>,
    documents: Vec<prose_document::Document>,
}
impl std::ops::Deref for Coordinated {
    type Target = Prepared;
    fn deref(&self) -> &Prepared {
        self.prepared.as_ref().expect("live coordination")
    }
}
impl Drop for Coordinated {
    fn drop(&mut self) {
        if let Some(prepared) = self.prepared.take() {
            preparation::retire_coordination(prepared);
        }
    }
}
impl Coordinated {
    pub(super) fn from_prepared(mut prepared: Prepared) -> Self {
        let documents = std::mem::take(&mut prepared.documents)
            .into_iter()
            .map(|data| prose_document::Document::new(data, preparation::retire_document))
            .collect();
        Self {
            prepared: Some(prepared),
            documents,
        }
    }
    #[cfg(test)]
    pub(super) fn new(reading: Coordination) -> Self {
        Self::from_prepared(Prepared::new(reading))
    }
    #[cfg(test)]
    pub(super) fn of(readings: Vec<Coordination>) -> Self {
        Self::from_prepared(Prepared::of(readings))
    }

    #[cfg(test)]
    pub(super) fn address(&self) -> usize {
        self.prepared.as_ref().expect("live coordination") as *const Prepared as usize
    }
    pub(super) fn document(
        &self,
        content: &markdown::Content,
    ) -> Option<&prose_document::Document> {
        self.contents()
            .position(|candidate| std::ptr::eq(candidate, content))
            .and_then(|index| self.documents.get(index))
    }

    /// The step of an item that took only one, which a test knows it did.
    #[cfg(test)]
    pub(super) fn step(&self) -> &Step {
        self.only().expect("one step")
    }

    /// The step of an item that took only one.
    pub(super) fn only(&self) -> Option<&Step> {
        match self.steps() {
            [only] => Some(only),
            _ => None,
        }
    }

    /// Whether the item is drawn as cards, a row for each of its steps,
    /// rather than as one line among the others.
    pub(super) fn is_card(&self) -> bool {
        self.steps().iter().any(Step::is_card)
    }

    /// Whether every step of the item is a message to another agent, so it
    /// folds with the messages beside it.
    pub(super) fn is_message(&self) -> bool {
        self.steps().iter().all(Step::is_message)
    }

    /// How many rows the item's card draws: one for each step.
    pub(super) fn rows(&self) -> usize {
        self.steps().len()
    }

    /// The saved pages whose previews the card draws, a step's at most.
    pub(super) fn shown_pages(&self) -> impl Iterator<Item = &crate::artifact::Shown> {
        self.steps().iter().filter_map(Step::shown_page)
    }

    /// What copying the card takes: each step's message or prompt, in
    /// the order it took them.
    pub(super) fn copy_text(&self) -> Option<String> {
        let words: Vec<String> = self.steps().iter().filter_map(Step::copy_text).collect();
        (!words.is_empty()).then(|| words.join("\n\n"))
    }

    /// What copying the row of the step at `place` takes.
    pub(super) fn copy_step_text(&self, place: usize) -> Option<String> {
        self.steps().get(place).and_then(Step::copy_text)
    }

    /// The item's glyph, where it is not the one its kind has: its first
    /// step's, which names what it set out to do.
    pub(super) fn glyph(&self) -> Option<Icon> {
        self.steps().first().and_then(Step::glyph)
    }

    /// How the item went, given how it `reported` it went: as the step that
    /// needs the reader first stands, so one message not sent among several
    /// sent is not lost.
    pub(super) fn status(&self, reported: ToolStatus) -> ToolStatus {
        let rank = |status: &ToolStatus| match status {
            ToolStatus::Running => 0,
            ToolStatus::Failed => 1,
            ToolStatus::Waiting => 2,
            ToolStatus::Stopped => 3,
            ToolStatus::Denied => 4,
            ToolStatus::Ended => 5,
            ToolStatus::Succeeded => 6,
        };
        self.steps()
            .iter()
            .map(|step| step.reading.status(reported))
            .min_by_key(rank)
            .unwrap_or(reported)
    }

    /// Whether any of the item's steps reached another agent.
    pub(super) fn involves_agents(&self) -> bool {
        self.steps()
            .iter()
            .any(|step| step.reading.involves_agents())
    }

    /// Whether the item's output is the provider's record of the agents it
    /// addressed rather than text for a reader.
    pub(super) fn output_is_agent_states(&self) -> bool {
        self.only()
            .is_some_and(|step| step.reading.output_is_agent_states())
    }

    /// The item's verb and what it acted on. Several steps are told in
    /// order, a step said again counted: "Looked up this session, then
    /// checked the inbox".
    pub(super) fn line(&self, listed: &dyn Fn(&str) -> Option<String>) -> (String, String) {
        let Some((first, rest)) = self.steps().split_first() else {
            return Default::default();
        };
        if rest.is_empty() {
            return first.line(listed);
        }
        // A step said again, the same thing to the same agent, is counted;
        // two agents this conversation names alike are not one.
        let mut said: Vec<(String, &Step, usize)> = Vec::new();
        for step in self.steps() {
            let line = step.summary_naming(listed);
            match said.last_mut() {
                Some((last, previous, count))
                    if *last == line && previous.reading.kind == step.reading.kind =>
                {
                    *count += 1
                }
                _ => said.push((line, step, 1)),
            }
        }
        let told: Vec<String> = said
            .into_iter()
            .map(|(line, _, count)| match count {
                1 => line,
                2 => format!("{line} twice"),
                count => format!("{line} {count} times"),
            })
            .collect();
        let (verb, label) = first.line(listed);
        let then = told[1..]
            .iter()
            .map(|line| {
                let mut letters = line.chars();
                letters.next().map_or_else(String::new, |first| {
                    format!(", then {}{}", first.to_lowercase(), letters.as_str())
                })
            })
            .collect::<String>();
        // The first step's own words, as its count reads them.
        let first_told = &told[0];
        let label = first_told
            .strip_prefix(verb.as_str())
            .map_or_else(|| label.clone(), |rest| rest.trim_start().to_owned());
        (verb, format!("{label}{then}"))
    }

    /// The item's line where the conversation's subagents are not to hand,
    /// for a summary formed without them.
    pub(super) fn summary(&self) -> String {
        self.summary_naming(&|_| None)
    }

    /// The item's line as one string, `listed` naming the agents this
    /// conversation lists.
    pub(super) fn summary_naming(&self, listed: &dyn Fn(&str) -> Option<String>) -> String {
        let (verb, label) = self.line(listed);
        if label.is_empty() {
            verb
        } else {
            format!("{verb} {label}")
        }
    }
}

const PLAN_VERB: &str = "Proposed a plan";
/// What a page's row says the agent did, before its title.
const ARTIFACT_VERB: &str = "Shared a page";
const ARTIFACT_REFUSED_VERB: &str = "Couldn't share";

/// How an answered plan stands, as its row's status, given how its call
/// `status` was reported with `output`.
fn plan_state(plan: &Plan, status: ToolStatus, output: &str) -> RowStatus {
    use disclosure::Mark;
    match (&plan.answer, status) {
        (Some(PlanAnswer::Approved(Some(how))), _) => {
            RowStatus::plain(format!("Approved, {how}"), Mark::Finished)
        }
        // A call answered before its result was settled reads as Claude
        // reported it: it ran, so the plan was approved.
        (Some(PlanAnswer::Approved(None)), _) | (None, ToolStatus::Succeeded) => {
            RowStatus::plain("Approved", Mark::Finished)
        }
        // Answered, but not approved: it ended without going ahead.
        (Some(PlanAnswer::KeptPlanning(_)), _) => RowStatus::plain("Kept planning", Mark::Stopped),
        (None, ToolStatus::Running) => {
            let plan = crate::sidebar::AttentionState::Plan;
            RowStatus::warning(plan.look().label).marked(Mark::Waiting(plan))
        }
        (None, ToolStatus::Failed) => RowStatus {
            detail: Some(last_line(output).to_owned()).filter(|line| !line.is_empty()),
            ..RowStatus::error("Failed")
        },
        // Refused permission to propose it: the person's answer, not a fault.
        (None, ToolStatus::Denied) => RowStatus {
            detail: Some(last_line(output).to_owned()).filter(|line| !line.is_empty()),
            ..RowStatus::plain("Denied", Mark::Denied)
        },
        (None, _) => RowStatus::plain("Not answered", Mark::Stopped),
    }
}

fn message_verb(kind: OutboundKind) -> &'static str {
    match kind {
        OutboundKind::Send => "Message to",
        OutboundKind::Ask => "Question to",
        OutboundKind::Reply => "Reply to",
        OutboundKind::Prompt => "Follow-up to",
        OutboundKind::Report => "Report to",
    }
}

/// Whom started agents are, as one phrase. One agent goes by its name, else
/// its task's first line, else its type, as its tab will name it, in plain
/// words.
fn started(spawn: &Spawn) -> String {
    match spawn.agents.as_slice() {
        [only] => [
            only.name.trim(),
            only.description
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or_default(),
            only.kind.trim(),
        ]
        .into_iter()
        .find(|text| !text.is_empty())
        .map_or_else(
            || "an agent".to_owned(),
            |line| reasoning::one_line(line).into_owned(),
        ),
        agents => format!("{} agents", agents.len()),
    }
}

/// A phrase for `agents`, as a step names them: by the names their tabs show
/// where this conversation lists them, or a name the agent was addressed by.
/// An agent known only by an ID, which is an address rather than a name, is
/// only counted.
fn agents_phrase(agents: &[String], listed: &dyn Fn(&str) -> Option<String>) -> String {
    let mut names = Vec::new();
    let mut unknown = 0;
    for agent in agents {
        match listed(agent) {
            Some(name) => names.push(name),
            None if !is_identifier(agent) => names.push(agent.clone()),
            None => unknown += 1,
        }
    }
    let names = names.join(", ");
    match (names.is_empty(), unknown) {
        (true, 0) => "agents".to_owned(),
        (true, 1) => "an agent".to_owned(),
        (true, count) => format!("{count} agents"),
        (false, 0) => names,
        (false, 1) => format!("{names} and another agent"),
        (false, count) => format!("{names} and {count} other agents"),
    }
}

/// A message's recipient: a name, and the session ID that tells it apart.
struct Recipient {
    name: String,
    /// A session's ID or a prefix of one.
    session: Option<String>,
    /// Whether the session runs now, so the reader can go to it.
    live: bool,
}

impl Recipient {
    /// The recipient by name. A session without a title goes by the
    /// short ID the CLI was given or reported, the one thing that tells it
    /// apart from another, and that the reader can look it up by.
    fn plain(&self) -> String {
        match (&self.session, self.name.is_empty()) {
            (Some(session), true) => {
                format!("session {}", session.get(..8).unwrap_or(session))
            }
            _ => self.name.clone(),
        }
    }

    /// As a row draws it: the name, which fades where the row runs short.
    fn shown(&self) -> String {
        row_name(&self.plain())
    }
}

/// Whom `message` went to, by the CLI's own account where it printed one
/// and otherwise as the agent named them.
fn recipient(
    message: &Outbound,
    reading: &Coordination,
    listed: &dyn Fn(&str) -> Option<String>,
) -> Recipient {
    if let Some(receipt) = &reading.outcome.receipt {
        // `session 95fcd1b9 "Title"`, `session 95fcd1b9`, or `the user`.
        if let Some(rest) = receipt.recipient.strip_prefix("session ") {
            let (session, title) = rest.split_once(' ').unwrap_or((rest, ""));
            return Recipient {
                name: title.trim_matches('"').to_owned(),
                session: Some(session.to_owned()),
                // An offline recipient is named by its lineage, which no
                // open pane has.
                live: receipt.arrival != Arrival::NextSession,
            };
        }
        return Recipient {
            name: receipt.recipient.clone(),
            session: None,
            live: false,
        };
    }
    let named = |name: String| Recipient {
        name,
        session: None,
        live: false,
    };
    let phrase = |agents: &[String]| named(agents_phrase(agents, listed));
    match message.kind {
        OutboundKind::Report => named("the chat that started it".into()),
        OutboundKind::Reply => named("a message".into()),
        _ if message.to == "parent" => named("the chat that started it".into()),
        // A `cagents` recipient is a session ID, or a prefix of one.
        _ if reading.cli && is_identifier(&message.to) => Recipient {
            name: String::new(),
            session: Some(message.to.clone()),
            live: true,
        },
        // The agents a provider's own tool reached, which a name the agent
        // gave them stands in for until the tool says which.
        _ if !reading.subagents.is_empty() => match reading.subagents.as_slice() {
            [agent] if listed(agent).is_none() && !is_identifier(&message.to) => {
                named(message.to.clone())
            }
            agents => phrase(agents),
        },
        _ if message.to == "*" => named("every teammate".into()),
        _ if message.to.contains(':') => named("another chat".into()),
        _ if message.to.is_empty() => named("an agent".into()),
        _ => phrase(std::slice::from_ref(&message.to)),
    }
}

fn is_identifier(word: &str) -> bool {
    word.len() >= 4 && word.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

fn step_succeeded(item: &chat::Item, step: &Step) -> bool {
    reported(item, step).0 == ToolStatus::Succeeded
}

/// How `step` of `item` went, as its reading reports it, and what it
/// printed: the step's own part of the output where the item took several.
fn reported<'a>(item: &'a chat::Item, step: &Step) -> (ToolStatus, &'a str) {
    reported_of(item, &step.reading)
}

/// [`reported`], for a step known by its `reading` alone.
fn reported_of<'a>(item: &'a chat::Item, reading: &Coordination) -> (ToolStatus, &'a str) {
    let reported = item.content.status().unwrap_or(ToolStatus::Succeeded);
    let output = match &item.content {
        ItemContent::Command { output, .. } | ItemContent::Tool { output, .. } => output.as_str(),
        _ => "",
    };
    let output = match &reading.sequence {
        // The output the step was read from; it only grows while the
        // command runs, so a range past its end reads as nothing yet.
        Some(sequence) => output.get(sequence.output.clone()).unwrap_or_default(),
        None => output,
    };
    (reading.status(reported), output)
}

/// Messages to other agents one after another, as the one row they fold
/// into: whom they went to, what they said, and how they stand together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MessageRun {
    verb: &'static str,
    /// How many: "11 agents" where each went to its own with the same
    /// words, otherwise "3 messages".
    count: String,
    /// The words they share, or else whom they went to, and the words when
    /// one agent was sent them again.
    preview: String,
    /// Whether the preview is the words each agent was sent.
    shared: bool,
    /// How the messages stand that the verb does not already count: a
    /// message not sent is counted by "Sent 2 of 3", and marked by the
    /// row's leading glyph.
    state: RowStatus,
    /// The leading glyph's state: whether every message failed, or some.
    status: Option<disclosure::Status>,
    /// How every message stands, counted whole, for the row's accessible
    /// name.
    told: String,
    /// Whom each message went to and how it stands, for the tooltip.
    each: Vec<(String, RowStatus)>,
    /// The whole of the words they share, for the tooltip and to copy.
    full: Option<String>,
}

/// One agent a run of messages went to: every name a send to it went by,
/// and the one the reader knows it by.
#[derive(Clone)]
struct Agent {
    names: Vec<String>,
    shown: String,
}

impl Agent {
    /// The one agent a message reached, by every name the send went by:
    /// what it was addressed to, the agent the provider resolved, and the
    /// session the CLI reports.
    fn sent(
        message: &Outbound,
        reading: &Coordination,
        listed: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let mut names = vec![message.to.clone()];
        for agent in &reading.subagents {
            names.push(agent.clone());
            names.extend(listed(agent));
        }
        if let Some(receipt) = &reading.outcome.receipt {
            match receipt.recipient.strip_prefix("session ") {
                Some(rest) => {
                    let (session, title) = rest.split_once(' ').unwrap_or((rest, ""));
                    names.push(session.to_owned());
                    names.push(title.trim_matches('"').to_owned());
                }
                None => names.push(receipt.recipient.clone()),
            }
        }
        names.retain(|name| !name.is_empty());
        Self {
            names,
            shown: recipient(message, reading, listed).plain(),
        }
    }

    /// Whether `other` is this agent: by a session or agent ID, matching
    /// any of its abbreviations, where both know one, since sessions that
    /// share a title are not one; otherwise by any name of theirs.
    fn is(&self, other: &Agent) -> bool {
        let ids = |agent: &Agent| {
            agent
                .names
                .iter()
                .filter(|name| is_identifier(name))
                .cloned()
                .collect::<Vec<_>>()
        };
        let (mine, theirs) = (ids(self), ids(other));
        if !mine.is_empty() && !theirs.is_empty() {
            return mine.iter().any(|id| {
                theirs
                    .iter()
                    .any(|their| id.starts_with(their.as_str()) || their.starts_with(id.as_str()))
            });
        }
        self.names.iter().any(|name| other.names.contains(name))
    }
}

impl MessageRun {
    /// The row `sent` folds into, `listed` naming the agents this
    /// conversation lists; `None` unless every step is a message.
    pub(super) fn of<'a>(
        sent: impl IntoIterator<Item = (&'a chat::Item, &'a Step)>,
        listed: &dyn Fn(&str) -> Option<String>,
    ) -> Option<Self> {
        let mut bodies = Vec::new();
        let mut agents: Vec<Agent> = Vec::new();
        let mut states = Vec::new();
        // Those the verb does not already count as not sent.
        let mut rest = Vec::new();
        let mut each = Vec::new();
        // How many messages did not go and how many agents they were for.
        let (mut unsent, mut missed) = (0, 0);
        // How many agents the messages reached between them, and whether
        // one went to every teammate, which is more than this can count.
        let (mut reached, mut everyone) = (0, false);
        // Whether a message before this one in its command is still going.
        let mut going: Option<(&str, bool)> = None;
        for (item, step) in sent {
            let reading = &step.reading;
            let Kind::Message(message) = &reading.kind else {
                return None;
            };
            let (status, output) = reported(item, step);
            let behind = going.is_some_and(|(id, going)| id == item.id && going);
            let state = unreached(step, status, output, behind)
                .unwrap_or_else(|| message_state(reading, message, status, output));
            going = Some((&item.id, behind || status == ToolStatus::Running));
            // A run that failed had its message all the same.
            let gone = left_run(reading).is_some() || went(&state);
            each.push((recipient(message, reading, listed).plain(), state.clone()));
            if gone || state.tone != Tone::Error {
                rest.push(state.clone());
            }
            states.push(state);
            // Compared whole, as the agent wrote them: messages that open
            // alike and differ further on are not one message.
            bodies.push(
                message
                    .body
                    .inline()
                    .map(|body| (body, step.plain.said.first())),
            );
            everyone |= message.to == "*" && reading.subagents.is_empty();
            let sends: Vec<Agent> = match reading.subagents.as_slice() {
                // One message to several agents reached each of them.
                several @ [_, _, ..] => several
                    .iter()
                    .map(|agent| Agent {
                        names: std::iter::once(agent.clone())
                            .chain(listed(agent))
                            .collect(),
                        shown: agents_phrase(std::slice::from_ref(agent), listed),
                    })
                    .collect(),
                _ => vec![Agent::sent(message, reading, listed)],
            };
            reached += sends.len();
            if !gone {
                unsent += 1;
                missed += sends.len();
            }
            for mut agent in sends {
                // The latest send to an agent names it best: it reached it.
                agents.retain_mut(|known| {
                    let same = known.is(&agent);
                    if same {
                        agent.names.append(&mut known.names);
                    }
                    !same
                });
                agents.push(agent);
            }
        }
        let count = bodies.len();
        // The same words to several is one message said to each of them,
        // which is what the reader needs from the row; different words are
        // told apart by whom they went to, each message's own row giving
        // its words.
        let full = match bodies.split_first() {
            Some((Some((first, said)), rest)) if !first.trim().is_empty() => rest
                .iter()
                .all(|body| body.is_some_and(|(body, _)| body == *first))
                .then(|| said.cloned().unwrap_or_default())
                .filter(|said| !said.trim().is_empty()),
            _ => None,
        };
        let shared = full.as_deref().map(one_line_of);
        let distinct = !everyone && agents.len() == reached;
        let mut recipients: Vec<&str> = Vec::new();
        for agent in &agents {
            if !recipients.contains(&agent.shown.as_str()) {
                recipients.push(&agent.shown);
            }
        }
        // Agents this conversation cannot tell apart by name are counted.
        let to = if recipients.len() < agents.len() {
            format!("to {} agents", agents.len())
        } else {
            format!("to {}", recipients.join(", "))
        };
        // Only the messages that went were sent; the rest are counted out
        // of all of them.
        let gone = count - unsent;
        let (verb, of) = match gone {
            0 => ("Did not send", String::new()),
            _ if gone == count => ("Sent", String::new()),
            gone => ("Sent", format!("{gone} of ")),
        };
        let (verb, count, preview, shares) = match shared {
            // One message to each of them, where any got it.
            Some(said) if distinct && gone > 0 => (
                "Messaged",
                match missed {
                    0 => format!("{} agents", agents.len()),
                    missed => format!("{} of {} agents", agents.len() - missed, agents.len()),
                },
                said,
                true,
            ),
            // The same words sent again, as a retry is, or to every
            // teammate, still say whom to.
            Some(said) => (
                verb,
                format!("{of}{count} messages"),
                format!("{to}: {said}"),
                false,
            ),
            None => (verb, format!("{of}{count} messages"), to, false),
        };
        let failed = states
            .iter()
            .filter(|state| state.tone == Tone::Error)
            .count();
        let status = match failed {
            0 => None,
            _ if failed == states.len() => Some(ToolStatus::Failed.into()),
            _ => Some(disclosure::Status::PartlyFailed),
        };
        // The accessible name counts every way they stand, or says the one
        // way all of them do.
        let every = counted(states.clone());
        let told = match every.as_slice() {
            [(only, _)] => only.text.to_string(),
            _ => count_terms(&every).collect::<Vec<_>>().join(" · "),
        };
        // The verb counts the messages not sent, and the leading glyph marks
        // them, so the state's words go to how the rest stand, such as a
        // run that failed; the tooltip says which went to whom.
        let state = if status == Some(disclosure::Status::PartlyFailed) {
            rollup(rest)
        } else {
            rollup(states)
        };
        Some(Self {
            verb,
            count,
            preview,
            shared: shares,
            state,
            status,
            told,
            each,
            full,
        })
    }

    /// The tooltip: whom each message went to and how it stands, then the
    /// words they share.
    pub(super) fn tip(&self) -> crate::interaction::RichTip<'static> {
        const LISTED: usize = 12;
        let mut tip = crate::interaction::RichTip::new(format!("{} {}", self.verb, self.count))
            .rows(
                self.each
                    .iter()
                    .take(LISTED)
                    .map(|(to, state)| state.tip_row(tip_label(to))),
            );
        if self.each.len() > LISTED {
            tip = tip.note(format!("and {} more", self.each.len() - LISTED));
        }
        if let Some(full) = &self.full {
            tip = tip.note_in(bounded(full), crate::interaction::TipTone::Primary);
        }
        tip
    }

    /// What the row says, as a single message's row says it: the verb and
    /// how many, which a state's words give way to, then the words they
    /// share or whom they went to.
    fn headline(&self) -> disclosure::Headline {
        let kept = format!("{} {}", self.verb, self.count);
        let text = match (self.preview.is_empty(), self.shared) {
            (true, _) => kept.clone(),
            (false, true) => format!("{kept}: {}", self.preview),
            (false, false) => format!("{kept} {}", self.preview),
        };
        disclosure::Headline::Line { text, kept }
    }

    /// The row as one line of plain text.
    pub(super) fn line(&self) -> String {
        let joint = if self.shared { ":" } else { "" };
        format!(
            "{} {}{joint} {} · {}",
            self.verb, self.count, self.preview, self.told
        )
    }
}

/// Whether a message in `state` went to its recipient, or may have: not
/// one refused, denied or never run. A prompt whose run failed went.
fn went(state: &RowStatus) -> bool {
    !matches!(state.text.as_ref(), "Not sent" | "Denied" | "Not run")
}

/// How several messages stand together. Where they all stand alike that is
/// the one word their rows say; otherwise each state is counted, those that
/// need the reader first - a message not sent, then one not confirmed, then
/// one still under way - and as many whole counts as a row's state shows,
/// the tooltip listing every message. Its mark is the first count's that
/// has one, which a row too narrow for the words keeps.
fn rollup(states: Vec<RowStatus>) -> RowStatus {
    let counted = counted(states);
    let tone = counted.first().map_or(Tone::Plain, |(state, _)| state.tone);
    let live = counted.iter().any(|(state, _)| state.live);
    if let [(only, _)] = counted.as_slice() {
        return RowStatus {
            detail: None,
            ..only.clone()
        };
    }
    let mut text = String::new();
    for term in count_terms(&counted) {
        let joined = if text.is_empty() {
            term
        } else {
            format!("{text} · {term}")
        };
        if !text.is_empty() && joined.chars().count() > disclosure::STATUS_CHARS {
            break;
        }
        text = joined;
    }
    // A failure is the leading glyph's to mark.
    let mark = counted
        .iter()
        .filter(|(state, _)| state.tone != Tone::Error)
        .find_map(|(state, _)| state.trailing(None).mark);
    RowStatus {
        mark,
        ..RowStatus::with(text, tone, live)
    }
}

/// Each state among `states` with how many stand so, those that need the
/// reader first.
fn counted(states: Vec<RowStatus>) -> Vec<(RowStatus, usize)> {
    let rank = |state: &RowStatus| match (state.tone, state.live) {
        (Tone::Error, _) => 0,
        (Tone::Warning, _) => 1,
        (Tone::Plain, true) => 2,
        (Tone::Plain, false) => 3,
    };
    let mut counted: Vec<(RowStatus, usize)> = Vec::new();
    for state in states {
        match counted.iter_mut().find(|(seen, _)| seen.text == state.text) {
            Some((_, count)) => *count += 1,
            None => counted.push((state, 1)),
        }
    }
    // A stable sort keeps states of one rank in the order they first came.
    counted.sort_by_key(|(state, _)| rank(state));
    counted
}

/// Each count as words that read on from a row's name: "2 queued".
fn count_terms(counted: &[(RowStatus, usize)]) -> impl Iterator<Item = String> + '_ {
    counted.iter().map(|(state, count)| {
        let mut words = state.text.chars();
        let first = words.next().map(|first| first.to_lowercase().to_string());
        format!("{count} {}{}", first.unwrap_or_default(), words.as_str())
    })
}

/// The run a `cagents` command of `reading` started or addressed, by which its
/// message reached the agent whatever the command itself ended with.
fn left_run(reading: &Coordination) -> Option<&Run> {
    reading.outcome.run.as_ref().filter(|_| reading.cli)
}

/// How `run` stands once the command that waited on it failed: as the run
/// does, but for one still at work, on which only the wait ended.
fn after_wait(run: &Run, reading: &Coordination) -> RowStatus {
    match run.state {
        Some(State::Accepted | State::Running) => RowStatus {
            detail: Some("The wait ended before the agent answered; its work goes on.".to_owned()),
            ..RowStatus::warning("No answer yet")
        },
        // The background service was lost, perhaps with the agent's turn.
        None => RowStatus {
            detail: Some("The wait ended before the agent answered.".to_owned()),
            ..RowStatus::warning("No answer yet")
        },
        Some(State::Failed) => RowStatus {
            detail: Some(match reading.outcome.error.as_deref() {
                Some(error) => error.to_owned(),
                None => last_line(&run.result).to_owned(),
            })
            .filter(|why| !why.is_empty()),
            ..run_status(run)
        },
        Some(_) => run_status(run),
    }
}

/// How a message stands, as its row's status: sending, waiting for an
/// answer, how it arrived, or why it was not sent.
fn message_state(
    reading: &Coordination,
    message: &Outbound,
    status: ToolStatus,
    output: &str,
) -> RowStatus {
    let receipt = reading.outcome.receipt.as_ref();
    let answered = !reading.outcome.messages.is_empty();
    match (status, receipt) {
        (ToolStatus::Running, _) if message.waits => RowStatus::live("Waiting for an answer"),
        (ToolStatus::Running, _) => RowStatus::live("Sending"),
        // An ask that timed out was still sent; only the answer is late.
        (ToolStatus::Failed, Some(receipt)) if message.waits => RowStatus {
            detail: Some(format!(
                "{}. No answer yet; it will arrive as a message.",
                arrival(receipt.arrival)
            )),
            ..RowStatus::warning("No answer yet")
        },
        // An ask prints its receipt only once its wait ends, so one
        // stopped while waiting was sent without saying so.
        (ToolStatus::Stopped, _) if message.waits => RowStatus::warning("Stopped waiting"),
        (ToolStatus::Stopped, None) => RowStatus {
            detail: Some("Stopped before it confirmed sending.".to_owned()),
            ..RowStatus::warning("Not confirmed")
        },
        // The person refused to let it go: their answer, not a fault.
        (ToolStatus::Denied, _) => RowStatus {
            detail: Some(failure(reading, output).to_owned()).filter(|why| !why.is_empty()),
            ..RowStatus::plain("Denied", disclosure::Mark::Denied)
        },
        (ToolStatus::Failed | ToolStatus::Stopped, _) => match left_run(reading) {
            // The agent has it; what failed is its work, or the wait for it.
            Some(run) => after_wait(run, reading),
            None => {
                let why = failure(reading, output);
                // Its answer was lost, so it may have arrived.
                let unconfirmed = reading.cli
                    && why.contains(crate::control::transcript_output::MAY_HAVE_BEEN_SENT);
                RowStatus {
                    detail: Some(why.to_owned()).filter(|why| !why.is_empty()),
                    ..if unconfirmed {
                        RowStatus::warning("Not confirmed")
                    } else {
                        RowStatus::error("Not sent")
                    }
                }
            }
        },
        // It went, and there is an answer to read: the word says so beside
        // the finish, as "delivered" would not.
        _ if answered => RowStatus::plain("Answered", disclosure::Mark::Finished),
        (_, Some(receipt)) => received(receipt.arrival),
        _ => match (reading.outcome.delivery, reading.outcome.run.as_ref()) {
            (Some(delivery), _) => RowStatus {
                // "Delivered" says all "Sent" would.
                detail: (!matches!(delivery, Delivery::Sent))
                    .then(|| delivered(delivery).to_owned()),
                ..match delivery {
                    Delivery::Queued => RowStatus::plain("Queued", disclosure::Mark::Pending),
                    // It went, and woke an agent that had stopped, which
                    // now works again: the word says so beside the finish.
                    Delivery::Resumed => RowStatus::plain("Resumed", disclosure::Mark::Finished),
                    Delivery::Inbox | Delivery::Sent => {
                        RowStatus::plain("Delivered", disclosure::Mark::Finished).quiet()
                    }
                }
            },
            // A prompt to an agent starts a run of it.
            (None, Some(run)) => run_status(run),
            (None, None) => RowStatus::plain("Delivered", disclosure::Mark::Finished).quiet(),
        },
    }
}

/// How a confirmed message reaches its recipient, in the card's status line.
fn arrival(arrival: Arrival) -> &'static str {
    match arrival {
        Arrival::WhenIdle => "Arrives when they are idle",
        Arrival::Steered => "Went into the turn they are working on",
        Arrival::Prompted => "Started their next turn",
        Arrival::NextStep => "Handed to them; arrives at their next step",
        Arrival::Handed => "Handed to them; not yet confirmed",
        Arrival::Inbox => "Left in their inbox; they see it only once they check it",
        Arrival::Hooked => "Arrives before their agent's next step",
        Arrival::HookedWhenWorking => "Arrives when their agent next starts working",
        Arrival::NextSession => "Held for their next session",
        Arrival::User => "Left in your inbox",
        Arrival::Started => "Started a run for them",
        Arrival::Queued => "Runs after their current work",
        Arrival::Behind => "Runs after messages sent to them earlier",
        Arrival::NoSlot => "Waits for a free agent slot",
        Arrival::Ended => "Ran for them; the run ended",
        Arrival::Unknown => "Run ended; may not have arrived",
        Arrival::Read => "Read from their inbox; the run may not have taken it",
    }
}

/// A confirmed message's row status: its word, and the full arrival behind it.
fn received(arrival_of: Arrival) -> RowStatus {
    RowStatus {
        detail: Some(arrival(arrival_of).to_owned()),
        ..match arrival_of {
            Arrival::WhenIdle
            | Arrival::NextSession
            | Arrival::Queued
            | Arrival::Behind
            | Arrival::NoSlot
            // A provider in a terminal that runs cagents' hook takes it
            // into its agent's turn by itself.
            | Arrival::Hooked
            | Arrival::HookedWhenWorking => RowStatus::plain("Queued", disclosure::Mark::Pending),
            // Any other provider in a terminal is never prompted: the message waits
            // until its agent reads its inbox, which nothing tells it to do.
            Arrival::Inbox => RowStatus::plain("In inbox", disclosure::Mark::Pending),
            // Their agent has it, and takes it at once or soon.
            Arrival::NextStep | Arrival::Handed => {
                RowStatus::plain("Handed over", disclosure::Mark::Pending)
            }
            // A run that ended had the message all the same.
            Arrival::Steered
            | Arrival::Prompted
            | Arrival::User
            | Arrival::Started
            | Arrival::Ended
            | Arrival::Read => RowStatus::plain("Delivered", disclosure::Mark::Finished).quiet(),
            Arrival::Unknown => RowStatus::warning("Not confirmed"),
        }
    }
}

/// What became of a message a provider's own tool sent, in the card's
/// status line.
fn delivered(delivery: Delivery) -> &'static str {
    match delivery {
        Delivery::Queued => "Queued for its next step",
        Delivery::Resumed => "Resumed it with this message",
        Delivery::Inbox => "Left in that chat's inbox",
        Delivery::Sent => "Sent",
    }
}

/// How a started agent's run stands, as a reader would say it.
pub(super) fn state_phrase(state: State) -> &'static str {
    match state {
        // It can wait for hours: behind another run, for a free slot, or
        // for its account's usage.
        State::Accepted => "Queued",
        State::Running => "Running",
        State::Waiting => "Waiting for an answer",
        State::Succeeded => "Finished",
        State::Failed => "Failed",
        State::Cancelled => "Cancelled",
        // Its work may have finished, partly or not at all: unlike a stop,
        // nobody cut it short, and unlike a failure, nothing is known to
        // have gone wrong.
        State::Interrupted => "Outcome unknown",
    }
}

/// Why a step failed: what the CLI said, or else the last thing it printed,
/// or that the command it was one of ended before reaching it.
fn failure<'a>(reading: &'a Coordination, output: &'a str) -> &'a str {
    if let Some(error) = reading.outcome.error.as_deref() {
        return error;
    }
    // The provider's map of the agents' states, keyed by their IDs, says
    // nothing a reader could act on, but for why an agent failed.
    if reading.output_is_agent_states() {
        return reading.outcome.agent_error.as_deref().unwrap_or_default();
    }
    match last_line(output) {
        "" if reading
            .sequence
            .as_ref()
            .is_some_and(|sequence| sequence.progress == Progress::Ahead) =>
        {
            NOT_REACHED
        }
        line => line,
    }
}

/// Whether `result`, what a native launch that did not go through came back
/// with, is the reason its row already gives, rather than an agent's answer.
fn told_as_failure(item: &chat::Item, reading: &Coordination, result: &str) -> bool {
    let (status, output) = reported_of(item, reading);
    !reading.cli
        && matches!(status, ToolStatus::Failed | ToolStatus::Denied)
        && result.trim() == failure(reading, output)
}

/// Whether the open detail of `item` draws, as a result of its own, what the
/// run one of its steps started or waited on came back with. It leaves out
/// the reason a launch did not go through, which the row says, and, where
/// the item is no `card`, a result its output shows. A selection and Find
/// ask this too, so they take only what is drawn.
pub(super) fn draws_result(item: &chat::Item, reading: &Coordination, card: bool) -> bool {
    card && reading
        .outcome
        .run
        .as_ref()
        .is_some_and(|run| !run.result.is_empty() && !told_as_failure(item, reading, &run.result))
}

/// Why a step whose output went elsewhere is not known to have worked.
const HIDDEN: &str = "Its output was hidden, so nothing shows whether it went through.";

/// Why an agent didn't start, where its launch gave no reason.
const NO_REASON: &str = "No reason was given.";

/// How many agents a chat can list and still be sure to list every one it
/// started. The daemon drops the oldest finished ones past 256; half of that
/// leaves room for the rows of refused launches, taken off the list since.
const WHOLE_AGENT_LIST: usize = 128;

/// Why a later invocation of a command that stopped early did nothing.
const NOT_REACHED: &str = "The command ended before it ran this.";

/// How a step stands that its command has not reached, where that is not
/// how the command stands: waiting behind a step still running, where
/// `behind` says one before it in its command is, or never run because the
/// command ended early; or one whose output went elsewhere, which then
/// shows nothing either way. `None` for a step the command reached and
/// shows.
fn unreached(step: &Step, status: ToolStatus, output: &str, behind: bool) -> Option<RowStatus> {
    let sequence = step.reading.sequence.as_ref()?;
    if !output.trim().is_empty() {
        return None;
    }
    if sequence.hidden && !behind && status != ToolStatus::Running {
        return Some(RowStatus {
            detail: Some(HIDDEN.to_owned()),
            ..RowStatus::warning("Not confirmed")
        });
    }
    if sequence.progress != Progress::Ahead {
        return None;
    }
    match status {
        ToolStatus::Running if behind => {
            Some(RowStatus::plain("Pending", disclosure::Mark::Pending))
        }
        ToolStatus::Failed | ToolStatus::Stopped => Some(RowStatus {
            detail: Some(NOT_REACHED.to_owned()),
            ..RowStatus::plain("Not run", disclosure::Mark::Stopped)
        }),
        _ => None,
    }
}

/// The last thing a command printed.
fn last_line(output: &str) -> &str {
    output
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
}

/// What a launch reported about the agent it started, for the row's
/// tooltip: how it was started, what it runs on ([`runs_on_with`]) and where.
fn spawn_details(reading: &Coordination, spawn: &Spawn, runs_on: &[String]) -> String {
    let mut parts: Vec<String> = Vec::new();
    if reading.cli {
        parts.push("cagents agent".to_owned());
    } else if let [agent] = spawn.agents.as_slice()
        && !agent.kind.trim().is_empty()
    {
        parts.push(reasoning::one_line(&agent.kind).into_owned());
    }
    parts.extend_from_slice(runs_on);
    if reading.cli {
        match (&spawn.placement, &spawn.channel) {
            // A channel is known here only by its ID, which is no name to
            // show.
            (Some(crate::agent_execution::Placement::Channel(_)), _) | (None, Some(_)) => {}
            (Some(crate::agent_execution::Placement::Worktree { path, .. }), _) => {
                parts.push(format!("Worktree view {}", path.display()))
            }
            (None, None) => {}
        }
    }
    let mut details = parts.join(" · ");
    if !spawn.directory.is_empty() {
        if !details.is_empty() {
            details.push_str(" · ");
        }
        details.push_str("in ");
        details.push_str(&spawn.directory);
    }
    details
}

/// What the agent a launch started runs on, as the launch reported it: its
/// provider, model and effort, which its row's open detail says beside how
/// it went. Its type is the row's to say ([`AgentType`]). Only what was
/// reported, as native children do not inherit the parent's model merely
/// because they share a provider.
fn runs_on_with(
    spawn: &Spawn,
    observed_model: Option<&str>,
    catalogs: &view::ModelCatalogs,
    own_models: &[chat::Model],
    fallback_provider: Option<Provider>,
) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let provider_raw = spawn.provider.trim();
    let parsed_provider = (!provider_raw.is_empty())
        .then(|| Provider::from_program(provider_raw))
        .flatten();
    if !provider_raw.is_empty() {
        parts.push(parsed_provider.map_or_else(
            || provider_raw.to_owned(),
            |provider| provider.label().to_owned(),
        ));
    }
    let effective_provider = if provider_raw.is_empty() {
        fallback_provider
    } else {
        parsed_provider
    };
    let mut split_effort = None;
    if let Some(model) = observed_model
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .or_else(|| Some(spawn.model.trim()).filter(|model| !model.is_empty()))
    {
        if let Some(provider) = effective_provider {
            let (label, effort) = catalogs.label_parts_with(provider, model, own_models);
            parts.push(label.into_owned());
            split_effort = effort;
        } else {
            parts.push(model.to_owned());
        }
    }
    let effort = Some(spawn.effort.trim())
        .filter(|effort| !effort.is_empty())
        .or(split_effort);
    if let Some(effort) = effort {
        parts.push(format!("{} effort", view::effort_label(effort)));
    }
    parts
}

#[cfg(test)]
fn runs_on(spawn: &Spawn, observed_model: Option<&str>) -> Vec<String> {
    runs_on_with(
        spawn,
        observed_model,
        &view::ModelCatalogs::default(),
        &[],
        None,
    )
}

/// How many characters of the name a row gives keep their place before the
/// words of its state give way: few enough that, in the narrowest chat
/// pane, the status after it keeps its place, and enough for "the
/// conversation that started it". The rest of the name fades where the row
/// runs short.
pub(super) const LABEL_CHARS: usize = 32;

/// The part of a launch's row that holds what its agent reported, which find
/// unfolds where it matches.
pub(super) const REPORT_PART: &str = "report";

/// `name` as a row's words carry it, to fade where the row runs short.
fn row_name(name: &str) -> String {
    Runtime::shown_whole(name)
}

/// The start of `name` that a row keeps in view before the words of its
/// state give way: its first [`LABEL_CHARS`] characters. It is measured,
/// never drawn.
pub(super) fn kept_name(name: &str) -> &str {
    let end = name
        .char_indices()
        .nth(LABEL_CHARS)
        .map_or(name.len(), |(end, _)| end);
    name[..end].trim_end()
}

/// How much of an agent's name the way into it, in a row's detail, shows.
pub(super) const OPEN_LABEL_CHARS: usize = 40;

/// How much of what a way in opens its name says, which is read out
/// whole where its drawn label fades: enough for any name a person gives,
/// bounded for a task's first line that stands in for one.
pub(super) const OPEN_NAME_CHARS: usize = 120;

/// The name of a way into `label`, as a screen reader says it.
pub(super) fn open_name(label: &str) -> String {
    format!(
        "Open {}",
        Runtime::short_description(label, OPEN_NAME_CHARS)
    )
}
/// How much of a message a row's tooltip shows.
const TIP_CHARS: usize = 600;
const TIP_LINES: usize = 12;

/// `text` as one line: its lines joined by spaces, bounded well past what
/// a row can show, which the row then cuts to its width.
fn one_line_of(text: &str) -> String {
    let mut line = String::new();
    for word in text.split_whitespace() {
        if line.len() > 240 {
            break;
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    line
}

/// The start of a message's markdown as one plain line, as a message row
/// shows what was said after whom it is from or to.
pub(super) fn message_preview(markdown: &str) -> String {
    one_line_of(&plain(markdown))
}

/// What an incoming message's or an agent's report's row previews of it,
/// and the launch a report folds into beneath its own, prepared with the
/// item rather than in each frame: the start of its body, or `None` for any
/// other item and for one with nothing to show.
pub(super) fn delivery_preview(content: &chat::ItemContent) -> Option<String> {
    let chat::ItemContent::Delivery {
        kind: chat::DeliveryKind::Message | chat::DeliveryKind::Report,
        body,
        ..
    } = content
    else {
        return None;
    };
    Some(message_preview(body)).filter(|preview| !preview.is_empty())
}

/// Markdown as the plain text a reader sees in it: its words, list markers
/// and line structure, without the syntax that styles them. Only as much of
/// it is read as a row or its tooltip can show.
fn plain(markdown: &str) -> String {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};
    let end = markdown
        .char_indices()
        .nth(4 * TIP_CHARS)
        .map_or(markdown.len(), |(end, _)| end);
    let source = chat::cut_markdown::cut(markdown, end);
    let mut text = String::new();
    // Each open list's next number, or `None` for a bulleted one.
    let mut lists: Vec<Option<u64>> = Vec::new();
    let break_block = |text: &mut String| {
        let kept = text.trim_end_matches([' ', '\n']).len();
        text.truncate(kept);
        if !text.is_empty() {
            text.push_str("\n\n");
        }
    };
    for event in Parser::new(&source) {
        match event {
            Event::Text(part) | Event::Code(part) | Event::InlineMath(part) => text.push_str(&part),
            Event::DisplayMath(part) | Event::Html(part) | Event::InlineHtml(part) => {
                text.push_str(&part)
            }
            Event::SoftBreak => text.push(' '),
            Event::HardBreak => text.push('\n'),
            Event::Rule => {
                break_block(&mut text);
                text.push_str("———");
            }
            Event::TaskListMarker(done) => text.push_str(if done { "☑ " } else { "☐ " }),
            Event::Start(Tag::List(first)) => {
                if lists.is_empty() {
                    break_block(&mut text);
                }
                lists.push(first);
            }
            Event::End(TagEnd::List(_)) => {
                lists.pop();
            }
            Event::Start(Tag::Item) => {
                let kept = text.trim_end_matches(' ').len();
                text.truncate(kept);
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                let depth = lists.len().saturating_sub(1);
                text.push_str(&"  ".repeat(depth));
                match lists.last_mut() {
                    Some(Some(number)) => {
                        text.push_str(&format!("{number}. "));
                        *number += 1;
                    }
                    _ => text.push_str("• "),
                }
            }
            Event::Start(Tag::Paragraph | Tag::Heading { .. } | Tag::BlockQuote(_))
            | Event::Start(Tag::CodeBlock(_) | Tag::Table(_))
                if lists.is_empty() =>
            {
                break_block(&mut text)
            }
            Event::End(TagEnd::TableRow | TagEnd::TableHead) => text.push('\n'),
            Event::End(TagEnd::TableCell) => text.push_str("  "),
            _ => {}
        }
    }
    text.trim().to_owned()
}

/// `text` as a tooltip row's label, which keeps to one line: cut shorter
/// than a line of a list, so the value beside it stays in the tip.
fn tip_label(text: &str) -> String {
    const CHARS: usize = 40;
    let mut label = one_line_of(text);
    if let Some((end, _)) = label.char_indices().nth(CHARS) {
        label.truncate(end);
        label = format!("{}…", label.trim_end());
    }
    label
}

/// `text` bounded for a tooltip, which wraps at its own width.
fn bounded(text: &str) -> String {
    let mut lines = text.trim().lines();
    let mut kept: String = lines
        .by_ref()
        .take(TIP_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    let mut cut = lines.next().is_some();
    if let Some((end, _)) = kept.char_indices().nth(TIP_CHARS) {
        kept.truncate(end);
        cut = true;
    }
    if cut {
        kept = format!("{}…", kept.trim_end());
    }
    kept
}

/// A one-row step's texts as a reader sees them, without their Markdown.
#[derive(Default)]
pub(super) struct Plain {
    /// The message, or each started agent's prompt in order; empty where it
    /// is not inline.
    said: Vec<String>,
    /// Each answer the step collected, in order.
    answers: Vec<String>,
    /// What the run it waited on returned.
    result: String,
}

impl Plain {
    fn of(reading: &Coordination) -> Self {
        let inline = |text: &Text| text.inline().map(plain).unwrap_or_default();
        Self {
            said: match &reading.kind {
                Kind::Message(message) => vec![inline(&message.body)],
                Kind::Spawn(spawn) => spawn
                    .agents
                    .iter()
                    .map(|agent| inline(&agent.prompt))
                    .collect(),
                // The row names the plan by its title, so what it says
                // follows it without the title again.
                Kind::Plan(plan) => vec![plain(&plan.untitled())],
                Kind::Artifact(_) | Kind::Act(_) => Vec::new(),
            },
            answers: reading
                .outcome
                .messages
                .iter()
                .map(|message| plain(&message.body))
                .collect(),
            result: reading
                .outcome
                .run
                .as_ref()
                .map(|run| plain(&run.result))
                .unwrap_or_default(),
        }
    }

    /// What the step collected, headed by whom it came from, for a tooltip
    /// where the row has no agent to open.
    fn collected(&self, reading: &Coordination) -> Vec<String> {
        reading
            .outcome
            .messages
            .iter()
            .zip(&self.answers)
            .map(|(answer, body)| (format!("From {}", answer.from), body.as_str()))
            .chain(
                reading
                    .outcome
                    .run
                    .as_ref()
                    .map(|_| ("Result".to_owned(), self.result.as_str())),
            )
            .filter(|(_, body)| !body.is_empty())
            .map(|(heading, body)| format!("{heading}:\n{body}"))
            .collect()
    }
}

/// What one coordination row draws.
struct Row {
    glyph: Icon,
    verb: Cow<'static, str>,
    /// Whom the step reached, whole.
    label: String,
    /// The same as the row draws it: an agent's name, any other name cut to
    /// fit the narrowest pane. It fades where the row runs short.
    shown: String,
    /// What follows the name and tells it apart, the number two agents of
    /// one name go by or a session's ID, which the row keeps whole.
    tag: String,
    /// The start of what was said or the task a CLI agent was given, after
    /// any destination, or the agents a step started.
    preview: String,
    /// Whether the preview is what was said, which follows the name after a
    /// colon rather than as another of the row's terms.
    quoted: bool,
    /// A single started agent's type, where its name is not already it.
    agent_type: Option<AgentType>,
    /// The whole of it, for the tooltip.
    full: String,
    /// What the agent a launch started runs on, as its model and effort,
    /// which the open detail gives beside how it went.
    runs_on: String,
    /// The start of what came back, which the closed row shows beneath its
    /// words: see [`Runtime::reply`].
    reply: Option<Reply>,
    state: RowStatus,
    /// How long the work it started took, where that is not the step's own
    /// time: an agent's, which runs on after the step that started it, and
    /// is none where its transcript carries no times. `None` for the step's.
    elapsed: Option<Option<disclosure::Elapsed>>,
    /// The agent the step reached, where this conversation can open it:
    /// from the row's detail and its context menu.
    open: Option<Opens>,
    /// Where it cannot, why: there is none, or there are several.
    several: bool,
    /// The menu's name for copying what the step said.
    copy: &'static str,
    /// The step's place among its item's steps, where it took several.
    place: Option<usize>,
}

/// The start of what came back to a step, as its closed row shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reply {
    /// What the step's agent did, for the row's accessible name, which
    /// says what the line beneath it is.
    verb: &'static str,
    /// One line of it, which fades where the row runs short.
    preview: String,
}

/// The type of agent a row started. Drawn, it follows the name as
/// `name · Type`, whole or not at all: the agent's name and how it stands
/// come first. The tooltip and the accessible name give it either way.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AgentType {
    name: String,
    /// Whether the row draws it: a type someone chose does, and the
    /// provider's default, which tells the reader nothing, does not.
    shown: bool,
}

impl AgentType {
    /// The type Claude Code starts an agent as when the call names none
    /// that someone chose.
    const CLAUDE_DEFAULT: &'static str = "general-purpose";

    fn of(provider: Provider, name: &str) -> Self {
        Self {
            shown: !(provider == Provider::Claude && name == Self::CLAUDE_DEFAULT),
            name: name.to_owned(),
        }
    }

    /// What the row draws of it.
    fn drawn(&self) -> Option<String> {
        self.shown.then(|| format!("· {}", self.name))
    }
}

/// Where a step reached several agents, where each of them opens.
const OPENS_SEVERAL: &str = "Open each agent from the inspector's Agents section.";

/// The agent or session a row's step reached, which this conversation can
/// open.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Opens {
    /// A subagent this conversation lists, by its ID.
    Subagent(String),
    /// Another session, by its ID.
    Session(String),
    /// An agent the CLI started, by its ID.
    Agent(String),
}

impl Opens {
    fn action(&self, target: Target) -> Action {
        match self {
            Self::Subagent(id) => Action::SelectSubagent(target, Some(id.clone())),
            Self::Session(id) => Action::OpenSession(id.clone()),
            Self::Agent(id) => Action::OpenAgent(id.clone()),
        }
    }

    /// The control's words, beside the row that names what it opens.
    fn label(&self) -> &'static str {
        match self {
            Self::Subagent(_) | Self::Agent(_) => "Open agent",
            Self::Session(_) => "Open chat",
        }
    }
}

impl Row {
    /// What the row says, as every step's row says it, in one run of the
    /// row's words: the verb and whom, then any agent type, then the start
    /// of what was said or done. The verb and the name, with the tag that
    /// tells it apart, are what a state's words give way to.
    fn headline(&self) -> disclosure::Headline {
        let join = |verb: &str, name: &str| {
            [verb, name]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        };
        let kept = join(&self.verb, &(kept_name(&self.shown).to_owned() + &self.tag));
        let mut text = join(&self.verb, &(self.shown.clone() + &self.tag));
        if let Some(kind) = self.agent_type.as_ref().and_then(AgentType::drawn) {
            text = join(&text, &kind);
        }
        if !self.preview.is_empty() {
            text.push_str(if self.quoted { ": " } else { " · " });
            text.push_str(&self.preview);
        }
        disclosure::Headline::Line { text, kept }
    }

    /// What the tooltip and a screen reader give whole: the agent's whole
    /// name where the row cut it, the outcome's reason, where a step that
    /// reached several agents opens them, and then the message or prompt.
    fn described(&self) -> (crate::interaction::RichTip<'static>, String) {
        // A warning or a failure names itself, as a narrow row keeps only
        // its mark; a plain state is either drawn or the working dot.
        let reason = match (self.state.tone, self.state.detail.as_deref()) {
            (Tone::Plain, detail) => detail.map(str::to_owned),
            // A state with no words of its own, such as an agent that
            // couldn't start, whose verb says so, gives only its reason.
            (_, Some(detail)) if self.state.text.is_empty() => Some(detail.to_owned()),
            (_, Some(detail)) => Some(format!("{}: {detail}", self.state.text)),
            (_, None) => Some(self.state.text.to_string()),
        }
        .filter(|reason| !reason.trim().is_empty());
        // The row fades its name where the pane runs short, so the tooltip
        // names it whole.
        let mut tip = crate::interaction::RichTip::new(format!("{} {}", self.verb, self.label));
        if let Some(reason) = reason {
            tip = tip.note_in(reason, self.state.tip_tone());
        }
        if self.several {
            tip = tip.note(OPENS_SEVERAL);
        }
        if !self.full.is_empty() {
            tip = tip.note_in(bounded(&self.full), crate::interaction::TipTone::Primary);
        }
        let name = [
            format!("{} {}", self.verb, self.label),
            self.state.text.to_string(),
            self.state.detail.clone().unwrap_or_default(),
            self.preview.clone(),
            self.agent_type
                .as_ref()
                .map(|kind| kind.name.clone())
                .unwrap_or_default(),
        ]
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
        (tip, name)
    }
}

/// A row's trailing status: a word or two, with the whole account of it in
/// the tooltip.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RowStatus {
    text: Cow<'static, str>,
    tone: Tone,
    /// Still under way, which a still dot beside its caption marks.
    live: bool,
    detail: Option<String>,
    /// The state's mark beside the row's time, where its tone and liveness
    /// do not say it.
    mark: Option<disclosure::Mark>,
    /// Whether the mark says all the words would, so the row draws only
    /// the mark; the words stay in the row's accessible name and tooltip.
    quiet: bool,
}

impl RowStatus {
    fn with(text: impl Into<Cow<'static, str>>, tone: Tone, live: bool) -> Self {
        Self {
            text: text.into(),
            tone,
            live,
            detail: None,
            mark: None,
            quiet: false,
        }
    }
    /// Marked beside the time, with its words still drawn.
    fn marked(self, mark: disclosure::Mark) -> Self {
        Self {
            mark: Some(mark),
            ..self
        }
    }
    /// Told by its mark alone, or for a failure by the row's leading glyph.
    fn quiet(self) -> Self {
        Self {
            quiet: true,
            ..self
        }
    }
    /// What the row's trailing column draws of this state, beside `elapsed`.
    fn trailing(&self, elapsed: Option<disclosure::Elapsed>) -> disclosure::Trailing {
        use disclosure::Mark;
        let mark = self.mark.or(match (self.tone, self.live) {
            (Tone::Plain, true) => Some(Mark::Working),
            (Tone::Warning, _) => Some(Mark::Attention),
            _ => None,
        });
        // After the row's name, the words read on from it.
        let detail = (!self.quiet && !self.text.is_empty()).then(|| {
            let mut words = self.text.chars();
            words
                .next()
                .map(|initial| initial.to_lowercase().chain(words).collect())
                .unwrap_or_default()
        });
        disclosure::Trailing {
            detail,
            mark,
            elapsed,
        }
    }
    /// A settled state, which a still mark tells where a narrow row has no
    /// room for its words: every such state names one, so none leaves the
    /// row's trailing slot empty.
    fn plain(text: impl Into<Cow<'static, str>>, mark: disclosure::Mark) -> Self {
        Self::with(text, Tone::Plain, false).marked(mark)
    }
    fn live(text: impl Into<Cow<'static, str>>) -> Self {
        Self::with(text, Tone::Plain, true)
    }
    fn warning(text: impl Into<Cow<'static, str>>) -> Self {
        Self::with(text, Tone::Warning, false)
    }
    fn error(text: impl Into<Cow<'static, str>>) -> Self {
        Self::with(text, Tone::Error, false)
    }
    /// The state as a tooltip row under `label`: its words as the value, in
    /// its tone, and its reason after them.
    fn tip_row(&self, label: String) -> crate::interaction::TipRow<'static> {
        let detail = self
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|detail| !detail.is_empty())
            // "Queued for its next step" goes on from "Queued".
            .map(|detail| {
                detail
                    .strip_prefix(&*self.text)
                    .map_or(detail, str::trim_start)
                    .to_owned()
            })
            .filter(|detail| !detail.is_empty());
        let row =
            crate::interaction::TipRow::new(label, self.text.to_string()).detail_maybe(detail);
        match self.tone {
            Tone::Plain => row,
            Tone::Warning | Tone::Error => row.warning(),
        }
    }

    /// The state in a sentence, as the row's open detail says it: its
    /// reason, which goes on from its words, as "Queued for its next step"
    /// does from "Queued", or else the words and the reason after them.
    fn told(&self) -> String {
        let detail = self
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|detail| !detail.is_empty());
        match detail {
            Some(detail) if self.text.is_empty() || detail.starts_with(&*self.text) => {
                detail.to_owned()
            }
            Some(detail) => format!("{}: {detail}", self.text),
            None => self.text.to_string(),
        }
    }

    /// The state's tone in a tooltip's note.
    fn tip_tone(&self) -> crate::interaction::TipTone {
        match self.tone {
            Tone::Plain => crate::interaction::TipTone::Secondary,
            Tone::Warning => crate::interaction::TipTone::Warning,
            Tone::Error => crate::interaction::TipTone::Error,
        }
    }
}

/// How a run stands, as a row's status. The agent that runs it is known
/// here only by its ID, an address rather than a name, so it is not said.
///
/// The state is the one the command printed, and nothing updates it: a run
/// it left accepted may have finished since, so the row says what stays true.
fn run_status(run: &Run) -> RowStatus {
    let mut status = match run.state {
        None | Some(State::Accepted) => {
            RowStatus::plain("Launch accepted", disclosure::Mark::Pending)
        }
        Some(state @ State::Failed) => RowStatus::error(state_phrase(state)).quiet(),
        Some(state @ (State::Interrupted | State::Cancelled)) => {
            RowStatus::warning(state_phrase(state))
        }
        Some(state @ State::Running) => RowStatus::live(state_phrase(state)).quiet(),
        Some(state @ State::Waiting) => RowStatus::live(state_phrase(state)),
        Some(state @ State::Succeeded) => {
            RowStatus::plain(state_phrase(state), disclosure::Mark::Finished).quiet()
        }
    };
    status.detail = run.timed_out.then(|| "The wait timed out".to_owned());
    status
}

/// A coordination row's context menu entry, for the item `row`.
#[derive(Clone, Copy, PartialEq, Eq)]
struct RowCommand<'a> {
    target: Target,
    row: &'a RowTarget,
    /// The row's place among its item's steps, where it took several.
    place: Option<usize>,
    entry: RowEntry<'a>,
}

/// What a coordination row's context menu entry does.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RowEntry<'a> {
    Copy,
    Toggle,
    Open(&'a Opens),
}

impl widget::menu::Action for RowCommand<'_> {
    type Message = Message;

    fn message(&self) -> Message {
        action(match self.entry {
            RowEntry::Copy => {
                let part = self.place.map_or(CopyPart::Text, CopyPart::Step);
                Action::Copy(self.target, self.row.clone(), part)
            }
            RowEntry::Toggle => step_toggle(self.target, self.row.clone(), self.place),
            RowEntry::Open(opens) => opens.action(self.target),
        })
    }
}

/// A folded run of messages' context menu entry: copy the words its first
/// message shares with the rest, or show or hide the group `key`.
#[derive(Clone, Copy, PartialEq, Eq)]
struct RunCommand<'a> {
    target: Target,
    key: &'a str,
    first: &'a RowTarget,
    copy: bool,
}

impl widget::menu::Action for RunCommand<'_> {
    type Message = Message;

    fn message(&self) -> Message {
        action(if self.copy {
            // Its first item can hold several of them, all in these words.
            Action::Copy(self.target, self.first.clone(), CopyPart::Step(0))
        } else {
            Action::ToggleTurn(self.target, self.key.to_owned())
        })
    }
}

/// The line beneath a closed row that tells the start of what came back,
/// muted under the row's words and marked as the detail's answers are.
fn reply_line(reply: &Reply) -> Element<'static, Message> {
    widget::row::with_children(vec![
        muted_glyph(Icon::Chat, design::COMPACT_ICON_SIZE),
        crate::ui_controls::FadeText::caption(reply.preview.clone())
            .class(cosmic::theme::Text::Custom(design::muted_text))
            .width(Length::Fill)
            .into(),
    ])
    .spacing(step::GAP_XS)
    .align_y(Alignment::Center)
    .width(Length::Fill)
    .into()
}

/// A glyph in the step rows' muted tone, at `size`: a row's lead at
/// [`design::LEADING_ICON_SIZE`], as a step row's, and its trailing arrow or a
/// caption's mark at [`design::COMPACT_ICON_SIZE`].
fn muted_glyph(icon: Icon, size: u16) -> Element<'static, Message> {
    crate::ui_controls::passive_icon(icon.handle(), size)
}

/// How a row's status reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
    Plain,
    /// It went, but not all the way.
    Warning,
    /// It did not go.
    Error,
}

/// A tracked task's state is independent of the tool that launched it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum BackgroundState<'a> {
    Working,
    Waiting,
    /// Alive, with its result so far delivered: nothing is asked of anyone.
    /// It holds its agent's caption where that names what it waits on.
    OnBackgroundWork(Option<&'a str>),
    Failed,
    Stopped,
    Denied,
    Ended,
    Finished,
    /// Known only from a listing: neither working here nor known to have
    /// finished.
    Unloaded(&'static str),
}

impl BackgroundState<'_> {
    fn caption(self) -> Cow<'static, str> {
        Cow::Borrowed(match self {
            Self::Working => "Working",
            Self::Waiting => "Waiting",
            Self::OnBackgroundWork(Some(caption)) => return Cow::Owned(caption.to_owned()),
            Self::OnBackgroundWork(None) => "Waiting on background work",
            Self::Failed => "Failed",
            Self::Stopped => "Stopped",
            Self::Denied => "Denied",
            Self::Ended => "Ended",
            Self::Finished => "Finished",
            Self::Unloaded(caption) => caption,
        })
    }

    /// The row's status for this state: a live caption while the agent works,
    /// and a warning while it waits on the person.
    ///
    /// The mark says each state but what an agent waits on, which its words
    /// name; a failure is the row's leading glyph's to mark.
    fn status(self) -> RowStatus {
        use disclosure::Mark;
        let caption = self.caption();
        match self {
            Self::Working => RowStatus::live(caption).quiet(),
            Self::Waiting => RowStatus::warning(caption)
                .marked(Mark::Waiting(crate::sidebar::AttentionState::Waiting))
                .quiet(),
            Self::Failed => RowStatus::error(caption).quiet(),
            Self::OnBackgroundWork(work) => RowStatus {
                quiet: work.is_none(),
                ..RowStatus::plain(caption, Mark::WaitingOnBackgroundWork)
            },
            Self::Stopped | Self::Ended => RowStatus::plain(caption, Mark::Stopped).quiet(),
            Self::Denied => RowStatus::plain(caption, Mark::Denied).quiet(),
            Self::Finished => RowStatus::plain(caption, Mark::Finished).quiet(),
            Self::Unloaded(_) => RowStatus::plain(caption, Mark::NotLoaded),
        }
    }
}

impl Runtime {
    /// The subagent of this conversation that `address` names: the ID it is
    /// listed under, or the one its provider addresses it by.
    pub(super) fn subagent(&self, address: &str) -> Option<&chat::Subagent> {
        let listed = self
            .agent_addresses
            .get(address)
            .map_or(address, String::as_str);
        self.snapshot
            .subagents
            .iter()
            .find(|agent| agent.id == listed)
    }

    /// The report `launch`'s agent came back with, which the launch's row
    /// holds in place of a row of its own, and its presentation once it has
    /// one. See [`turn::group`].
    pub(super) fn folded_report(&self, launch: &chat::Item) -> Option<(&chat::Item, &CachedItem)> {
        let &(_, report) = self.reports.get(&launch.id)?;
        let report = self.snapshot.items.get(report)?;
        let cached = self
            .cache
            .get(super::row_cache_key(&self.parent_cache_keys, report))?;
        Some((report, cached))
    }

    /// A listed agent's full name and distinguishing ordinal. Transcript rows
    /// bound their own visible previews while retaining this accessible name.
    pub(super) fn listed_agent_name(&self, address: &str) -> Option<String> {
        self.subagent(address)
            .map(|agent| self.child_label(agent, usize::MAX).into_owned())
    }

    /// How a row names a listed agent: as its tab does, but with as much of
    /// its name as the row has room for, which comes before the agent's type
    /// or the start of what was said, and apart from the number that tells
    /// it from another of its name, which the row keeps whole.
    fn row_agent_name(&self, agent: &chat::Subagent) -> (String, String) {
        let name = row_name(&self.child_name(agent));
        match self.child_ordinal(agent) {
            1 => (name, String::new()),
            ordinal => (name, format!(" {ordinal}")),
        }
    }

    /// The agents a step names that this conversation lists, each once.
    fn listed_subagents<'a>(&'a self, step: &'a Step) -> impl Iterator<Item = &'a chat::Subagent> {
        let mut seen = Vec::new();
        step.reading
            .subagents
            .iter()
            .filter_map(|address| self.subagent(address))
            .filter(move |agent| {
                let new = !seen.contains(&agent.id);
                if new {
                    seen.push(agent.id.clone());
                }
                new
            })
    }

    /// The card `item`'s coordination draws: a row for each of its steps,
    /// each opening to its own detail beneath it.
    pub(super) fn coordination_card<'a>(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        coordinated: &Coordinated,
        settings: markdown::Settings,
    ) -> Element<'a, Message> {
        self.coordination_card_with_page_head(item, cached, coordinated, settings, Vec::new())
    }

    /// The card, its page previews `page_heads`, one for each step in
    /// order where it has one kept, drawn as they are rather than again.
    ///
    /// An item's only step opens with the item, as any step's row does. Of
    /// several, as one command's `cagents` invocations are, each row opens
    /// its own step beneath it, and the command they share is folded once,
    /// at the card's foot, while any of them is open.
    pub(super) fn coordination_card_with_page_head<'a>(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        coordinated: &Coordinated,
        settings: markdown::Settings,
        page_heads: Vec<Option<Element<'a, Message>>>,
    ) -> Element<'a, Message> {
        let mut page_heads = page_heads
            .into_iter()
            .chain(std::iter::repeat_with(|| None));
        let several = coordinated.steps().len() > 1;
        // A row for each step, in the order the item took them; one that only
        // looked something up is a line among them where it ran beside
        // others, and nothing of its own where it is the item's one step.
        let mut rows: Vec<Element<'a, Message>> = Vec::new();
        let mut only: Option<Row> = None;
        let mut opened = false;
        let step_entries: Vec<_> = self
            .step_rows(item, coordinated)
            .zip(page_heads.by_ref())
            .filter(|((step, row), _)| row.is_some() || step.shown_page().is_some())
            .collect();
        let entry_count = step_entries.len();
        for (entry_index, ((step, row), page_head)) in step_entries.into_iter().enumerate() {
            let has_following = entry_index + 1 < entry_count;
            match (row, step.shown_page()) {
                (Some(row), _) => {
                    let open = self.step_open(item, row.place);
                    opened |= open;
                    if !several {
                        rows.push(self.row_view(item, &row, open));
                        only = Some(row);
                        continue;
                    }
                    // The row keeps its place in the widget tree whether or
                    // not its detail shows, so the row pressed to open it
                    // keeps keyboard focus.
                    let detail: Element<'a, Message> = if open {
                        let mut parts = vec![
                            step::hairline_divider(),
                            self.detail_with_actions(
                                item,
                                self.step_detail_rows(item, cached, step, Some(&row), settings),
                                row.place,
                            ),
                        ];
                        if has_following {
                            parts.push(step::hairline_divider());
                        }
                        widget::column::with_children(parts)
                            .width(Length::Fill)
                            .into()
                    } else {
                        widget::Space::new().into()
                    };
                    rows.push(
                        widget::column::with_children(vec![
                            self.row_view(item, &row, open),
                            detail,
                        ])
                        .width(Length::Fill)
                        .into(),
                    );
                }
                (None, Some(shown)) => rows.push(match page_head {
                    Some(head) => head,
                    None => self.artifact_view(item, shown, step.place),
                }),
                (None, None) => {}
            }
        }
        if rows.is_empty() {
            return widget::Space::new().into();
        }
        let mut children: Vec<Element<'a, Message>> = vec![
            widget::column::with_children(rows)
                .spacing(step::GAP_XS)
                .width(Length::Fill)
                .into(),
        ];
        // Open, the card is framed and set out as a step's row is.
        if opened {
            match (several, coordinated.only(), only.as_ref()) {
                (false, Some(step), Some(row)) => {
                    let mut detail = self.step_detail_rows(item, cached, step, Some(row), settings);
                    detail.extend(self.call_fold(item, cached, settings, false));
                    children.push(step::hairline_divider());
                    children.push(self.detail_with_actions(item, detail, None));
                }
                _ => {
                    if let Some(call) = self.call_fold(item, cached, settings, true) {
                        children.push(step::hairline_divider());
                        children.push(
                            widget::container(call)
                                .padding(
                                    iced::Padding::from([step::GAP_S, step::GAP_M])
                                        .bottom(step::GAP_S),
                                )
                                .width(Length::Fill)
                                .into(),
                        );
                    }
                }
            }
        }
        step::expanded_row_container(
            widget::column::with_children(children).width(Length::Fill),
            opened,
        )
    }

    /// An open step's detail `rows`, set out as a step's is, with the
    /// actions that copy it: the item's message, or where it took several
    /// steps, the message of the step at `place`.
    fn detail_with_actions<'a>(
        &self,
        item: &chat::Item,
        rows: Vec<Element<'static, Message>>,
        place: Option<usize>,
    ) -> Element<'a, Message> {
        let part = place.map(CopyPart::Step);
        widget::container(view::message_actions(
            widget::column::with_children(rows)
                .spacing(space::S)
                .width(Length::Fill)
                .into(),
            match &part {
                Some(part) => self.step_copy(item, part),
                None => self.message_copy(item),
            },
            Alignment::Start,
            self.row_copy_state(item, part.as_ref()).is_telling(),
        ))
        .padding(iced::Padding::from([step::GAP_S, step::GAP_M]).bottom(step::GAP_M))
        .width(Length::Fill)
        .into()
    }

    /// Copying one step's message, the step `part` names, with what the
    /// copy did beside it.
    fn step_copy(&self, item: &chat::Item, part: &CopyPart) -> Element<'static, Message> {
        let state = self.row_copy_state(item, Some(part));
        let mut controls = vec![small_icon(
            state.icon(),
            state.label("Copy this message"),
            Action::Copy(self.target, self.row_target(item), part.clone()),
        )];
        controls.extend(state.said());
        widget::row::with_children(controls)
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center)
            .into()
    }

    /// Whether the detail of `item`'s step at `place` is open: an item's
    /// only step opens with the item, and each of several on its own.
    pub(super) fn step_open(&self, item: &chat::Item, place: Option<usize>) -> bool {
        match place {
            None => self.row_expanded(item),
            Some(_) => self.row_part_unfolded(item, &step_part(place, OPEN_PART)),
        }
    }

    /// What opens or closes the detail of `item`'s step at `place`.
    fn step_toggle(&self, item: &chat::Item, place: Option<usize>) -> Action {
        step_toggle(self.target, self.row_target(item), place)
    }

    /// Which of the card's details show: each step's, then the call they
    /// share. Whatever draws the card keeps it apart by these.
    pub(super) fn card_disclosure(
        &self,
        item: &chat::Item,
        coordinated: &Coordinated,
    ) -> Vec<bool> {
        let mut open: Vec<bool> = coordinated
            .steps()
            .iter()
            .map(|step| self.step_open(item, step.place))
            .collect();
        let call = open.contains(&true) && self.row_part_unfolded(item, CALL_PART);
        open.push(call);
        open
    }

    /// The tool call or command behind the card's steps, folded beneath
    /// what they said: its input repeats the message, and its output how
    /// it went and the IDs it went by, which are no reader's words. `None`
    /// where the call leaves nothing of its own to show.
    fn call_fold(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        settings: markdown::Settings,
        shared: bool,
    ) -> Option<Element<'static, Message>> {
        let label = match (&item.content, shared) {
            (ItemContent::Command { .. }, true) => "Shared command",
            (ItemContent::Command { .. }, false) => "Command",
            (ItemContent::Tool { .. }, true) => "Shared tool call",
            (ItemContent::Tool { .. }, false) => "Tool call",
            _ => return None,
        };
        let open = self.row_part_unfolded(item, CALL_PART);
        // Only build `raw_detail` widgets when the fold is actually open; while
        // folded, check emptiness cheaply without allocating view elements.
        let body: Element<'static, Message> = if open {
            let rows = self.raw_detail(item, cached, settings);
            if rows.is_empty() {
                return None;
            }
            widget::column::with_children(rows)
                .spacing(space::S)
                .width(Length::Fill)
                .into()
        } else if self.has_raw_detail(item, cached) {
            widget::Space::new().into()
        } else {
            return None;
        };
        let toggle = disclosure::row(
            label.to_owned(),
            label.to_owned(),
            step::kind_glyph(&item.content),
            None,
            None,
            Some(open),
            Some(Action::Unfold(
                self.target,
                self.row_target(item),
                CALL_PART.to_owned(),
            )),
        );
        // The toggle keeps its place whether or not the call shows.
        Some(
            widget::column::with_children(vec![toggle, body])
                .spacing(if open { space::S } else { 0.0 })
                .width(Length::Fill)
                .into(),
        )
    }

    /// Each step of `item`'s coordination with the row it draws, in the
    /// order it took them: `None` for a page the daemon kept, which draws
    /// its own card, and for the lone step of an item that only looked
    /// something up, which draws nothing of its own.
    fn step_rows<'c>(
        &self,
        item: &chat::Item,
        coordinated: &'c Coordinated,
    ) -> impl Iterator<Item = (&'c Step, Option<Row>)> {
        let several = coordinated.steps().len() > 1;
        // Whether a step before this one is still going.
        let mut behind = false;
        coordinated.steps().iter().map(move |step| {
            let (status, output) = reported(item, step);
            let unreached = unreached(step, status, output, behind);
            behind |= status == ToolStatus::Running;
            let row = match (&step.reading.kind, &step.reading.outcome.artifact) {
                (Kind::Artifact(_), Some(_)) => None,
                (Kind::Message(message), _) => {
                    Some(self.message_row(step, message, status, output))
                }
                (Kind::Spawn(spawn), _) => Some(self.spawn_row(step, spawn, status, output)),
                (Kind::Plan(plan), _) => Some(Self::plan_row(step, plan, status, output)),
                (Kind::Artifact(artifact), None) => {
                    Some(Self::artifact_row(step, artifact, status, output))
                }
                (Kind::Act(_), _) if several => Some(self.act_row(step, status, output)),
                (Kind::Act(_), _) => None,
            };
            let row = row.map(|row| {
                let row = Row {
                    reply: self.reply(item, step, status == ToolStatus::Succeeded),
                    ..row
                };
                match unreached {
                    Some(state) => Row { state, ..row },
                    None => row,
                }
            });
            (step, row)
        })
    }

    fn message_row(
        &self,
        step: &Step,
        message: &Outbound,
        status: ToolStatus,
        output: &str,
    ) -> Row {
        let reading = &step.reading;
        let whole = |id: &str| {
            self.subagent(id)
                .map(|agent| self.child_label(agent, usize::MAX).into_owned())
        };
        let recipient_whole = recipient(message, reading, &whole);
        let listed: Vec<&chat::Subagent> = self.listed_subagents(step).collect();
        let joined = |agent: &chat::Subagent| {
            let (name, tag) = self.row_agent_name(agent);
            name + &tag
        };
        let drawn = recipient(message, reading, &|id| self.subagent(id).map(joined));
        // One listed agent is named apart from its number, as a started one
        // is; a phrase for several fades as one.
        let (shown, tag) = match listed.as_slice() {
            [agent] if drawn.session.is_none() && drawn.name == joined(agent) => {
                self.row_agent_name(agent)
            }
            _ => (drawn.shown(), String::new()),
        };
        // A session the CLI refused to send to may not exist, so there is
        // no way into it; the row's detail gives the reason and the command.
        // One that began a run has a recipient, however the run went.
        let refused = status == ToolStatus::Failed
            && reading.outcome.receipt.is_none()
            && reading.outcome.run.is_none();
        let open = match (listed.as_slice(), &recipient_whole.session) {
            ([agent], _) => Some(Opens::Subagent(agent.id.clone())),
            (_, Some(session)) if recipient_whole.live && !refused => {
                Some(Opens::Session(session.clone()))
            }
            _ => None,
        };
        let quoted = matches!(message.body, Text::Inline(_));
        let (preview, full) = match &message.body {
            Text::Inline(_) => {
                let body = step.plain.said.first().cloned().unwrap_or_default();
                (one_line_of(&body), body)
            }
            Text::File(path) => {
                let text = format!("The contents of {path}");
                (text.clone(), text)
            }
            _ => {
                let text = "Read from standard input".to_owned();
                (text.clone(), text)
            }
        };
        let state = message_state(reading, message, status, output);
        // What it answered is in the open detail, and in the agent's
        // transcript; where there is no agent to open, the tooltip gives it
        // too.
        let mut full = vec![full];
        if open.is_none() {
            full.extend(step.plain.collected(reading));
        }
        Row {
            place: step.place,
            glyph: Icon::Send,
            verb: message_verb(message.kind).into(),
            label: recipient_whole.plain(),
            shown,
            tag,
            preview,
            quoted,
            agent_type: None,
            full: full.join("\n\n").trim().to_owned(),
            runs_on: String::new(),
            reply: None,
            state,
            elapsed: None,
            several: open.is_none() && listed.len() > 1,
            open,
            // Without the text inline, copying takes the raw call.
            copy: match message.body.inline() {
                Some(_) => "Copy message",
                None => "Copy tool call",
            },
        }
    }

    /// A plan, named by its title, with what was asked to change where the
    /// person kept it planning. A plan with no title is named by the start
    /// of what it says; beside a title, that start is cut to a letter or two
    /// by how the plan was answered, and says nothing the title doesn't.
    fn plan_row(step: &Step, plan: &Plan, status: ToolStatus, output: &str) -> Row {
        let said = step.plain.said.first().cloned().unwrap_or_default();
        let preview = match &plan.answer {
            Some(PlanAnswer::KeptPlanning(feedback)) if !feedback.is_empty() => {
                one_line_of(&plain(feedback))
            }
            _ if plan.title.is_empty() => one_line_of(&said),
            _ => String::new(),
        };
        Row {
            place: step.place,
            glyph: Icon::List,
            verb: PLAN_VERB.into(),
            label: plan.title.clone(),
            shown: row_name(&plan.title),
            tag: String::new(),
            preview,
            quoted: false,
            agent_type: None,
            full: said.trim().to_owned(),
            runs_on: String::new(),
            reply: None,
            state: plan_state(plan, status, output),
            elapsed: None,
            open: None,
            several: false,
            copy: if plan.text.trim().is_empty() {
                "Copy tool call"
            } else {
                "Copy plan"
            },
        }
    }

    /// A step that only looked something up or acted on its own, drawn as
    /// a row where it ran among others that are: what it did, and how it
    /// went.
    fn act_row(&self, step: &Step, status: ToolStatus, output: &str) -> Row {
        let (verb, label) = step.line(&|id| self.listed_agent_name(id));
        let state = match status {
            ToolStatus::Running => RowStatus::live("Running"),
            ToolStatus::Failed | ToolStatus::Stopped => RowStatus {
                detail: Some(failure(&step.reading, output).to_owned())
                    .filter(|why| !why.is_empty()),
                ..RowStatus::error(if status == ToolStatus::Failed {
                    "Failed"
                } else {
                    "Stopped"
                })
            },
            ToolStatus::Denied => RowStatus {
                detail: Some(failure(&step.reading, output).to_owned())
                    .filter(|why| !why.is_empty()),
                ..RowStatus::plain("Denied", disclosure::Mark::Denied)
            },
            // As any step's row says it, by the mark alone.
            _ => RowStatus::plain("Done", disclosure::Mark::Finished).quiet(),
        };
        Row {
            place: step.place,
            glyph: step.glyph().unwrap_or(Icon::Terminal),
            verb: verb.into(),
            shown: row_name(&label),
            full: String::new(),
            runs_on: String::new(),
            reply: None,
            label,
            tag: String::new(),
            preview: String::new(),
            quoted: false,
            agent_type: None,
            state,
            elapsed: None,
            open: None,
            several: false,
            copy: "Copy tool call",
        }
    }

    /// A page before the daemon kept it, or where it didn't: what the agent
    /// called it, and how the step went.
    fn artifact_row(step: &Step, artifact: &Artifact, status: ToolStatus, output: &str) -> Row {
        let title = artifact.given_title();
        let failed = |text| RowStatus {
            detail: Some(failure(&step.reading, output).to_owned()).filter(|line| !line.is_empty()),
            ..RowStatus::error(text)
        };
        // A refused page was never shared, so the row doesn't say it was.
        let (verb, state) = match status {
            ToolStatus::Running => ("Sharing a page", RowStatus::live("Saving")),
            ToolStatus::Failed => (ARTIFACT_REFUSED_VERB, failed("Failed")),
            ToolStatus::Denied => (
                ARTIFACT_REFUSED_VERB,
                RowStatus {
                    detail: Some(last_line(output).to_owned()).filter(|line| !line.is_empty()),
                    ..RowStatus::plain("Denied", disclosure::Mark::Denied)
                },
            ),
            ToolStatus::Stopped => (
                ARTIFACT_REFUSED_VERB,
                RowStatus::plain("Stopped", disclosure::Mark::Stopped),
            ),
            // It ran, and likely kept the page, but what it printed doesn't
            // name the copy, as when its output was cut or piped elsewhere.
            _ => (
                ARTIFACT_VERB,
                RowStatus {
                    detail: Some("The command's output didn't name the saved copy.".to_owned()),
                    ..RowStatus::plain("Can't open from here", disclosure::Mark::Finished)
                },
            ),
        };
        // Why a page wasn't shared is the row's one clue, so it leads.
        let preview = match status {
            ToolStatus::Failed | ToolStatus::Denied => state
                .detail
                .as_deref()
                .and_then(|detail| detail.lines().map(str::trim).find(|line| !line.is_empty()))
                .unwrap_or_default()
                .to_owned(),
            _ => String::new(),
        };
        Row {
            place: step.place,
            glyph: Icon::Browser,
            verb: verb.into(),
            shown: row_name(&title),
            label: title.clone(),
            tag: String::new(),
            preview,
            quoted: false,
            agent_type: None,
            full: title,
            runs_on: String::new(),
            reply: None,
            state,
            elapsed: None,
            open: None,
            several: false,
            copy: "Copy title",
        }
    }

    /// A page the agent showed, kept by the daemon: its title, what it is,
    /// and the one control the card is for, which opens it. The card's menu
    /// shows the command behind it, as a row's does.
    pub(super) fn artifact_view(
        &self,
        item: &chat::Item,
        shown: &crate::artifact::Shown,
        place: Option<usize>,
    ) -> Element<'static, Message> {
        #[cfg(test)]
        super::view::PAGE_CARD_VIEWS.with(|built| built.set(built.get() + 1));
        let title = design::transcript_name(shown.title.clone())
            .wrapping(iced::widget::text::Wrapping::WordOrGlyph);
        let (preview, mark) = self.page_preview(shown);
        // The room held for a preview says what will fill it.
        let drawing = matches!(preview, page_previews::Shown::Pending(_, true));
        let kind = design::caption(format!(
            "Web page · {}{}",
            crate::artifact::size_label(shown.bytes),
            if drawing {
                " · Drawing a preview…"
            } else {
                ""
            }
        ))
        .class(cosmic::theme::Text::Custom(design::muted_text));
        let mut labels = vec![title.into(), kind.into()];
        // A page that couldn't be drawn says why, where its preview would be
        // missed; it still opens.
        if let page_previews::Shown::Failed(reason) = &preview {
            labels.push(
                design::caption(format!("No preview: {reason}"))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            );
        }
        // The card is the control: anywhere on it opens the page, as a row
        // opens from anywhere on it, so the pointer and the keyboard meet
        // one way in. "Open" says so where the eye ends.
        let affordance = widget::row::with_children(vec![
            muted_glyph(Icon::Open, design::COMPACT_ICON_SIZE),
            design::heading("Open").into(),
        ])
        .spacing(step::GAP_XS)
        .align_y(Alignment::Center);
        let content = widget::row::with_children(vec![
            muted_glyph(Icon::Browser, design::LEADING_ICON_SIZE),
            widget::column::with_children(labels)
                .spacing(step::GAP_XS)
                .width(Length::Fill)
                .into(),
            affordance.into(),
        ])
        .spacing(step::GAP_M)
        .align_y(Alignment::Center)
        .width(Length::Fill);
        // The top of the page sits above its name, inside the one control
        // that opens it. It is a picture of the page, never the page.
        let picture = match preview {
            page_previews::Shown::Ready(handle) => Some(page_previews::image(handle)),
            page_previews::Shown::Pending(size, _) => Some(page_previews::room(size)),
            page_previews::Shown::Unpromised
            | page_previews::Shown::Failed(_)
            | page_previews::Shown::Nothing => None,
        };
        let pictured = picture.is_some();
        let content: Element<'static, Message> = match picture {
            Some(picture) => widget::column::with_children(vec![picture, content.into()])
                .spacing(step::GAP_M)
                .width(Length::Fill)
                .into(),
            None => content.into(),
        };
        let body = crate::interaction::a11y_target(
            widget::button::custom(content)
                .name(format!("Open page {}", shown.title))
                .description("Opens the page in a browser")
                .class(crate::ui_controls::control_style(false, None))
                .padding(step::GAP_M)
                .width(Length::Fill)
                .on_press(action(Action::OpenArtifact(self.target, shown.clone()))),
        );
        let body = crate::interaction::tooltip(body, "Opens the page in a browser".to_owned());
        let owner = self.row_target(item);
        let expanded = self.row_expanded(item);
        // As a step row's own button does, this reaches the command behind
        // the card from the keyboard.
        let details = crate::ui_controls::icon_button(
            if expanded {
                Icon::ChevronDown
            } else {
                Icon::ChevronRight
            },
            if expanded {
                "Hide details"
            } else {
                "Show details"
            },
        )
        .on_press(action(Action::Toggle(self.target, owner.clone())));
        // Beside a picture, the details button stays level with the page's
        // name, under the picture.
        let details: Element<'static, Message> = if pictured {
            widget::container(details)
                .padding(iced::Padding {
                    bottom: step::GAP_M,
                    ..iced::Padding::ZERO
                })
                .into()
        } else {
            details.into()
        };
        let row = widget::row::with_children(vec![body, details])
            .spacing(step::GAP_XS)
            .padding(iced::Padding {
                right: step::GAP_S,
                ..iced::Padding::ZERO
            })
            .align_y(if pictured {
                Alignment::End
            } else {
                Alignment::Center
            })
            .width(Length::Fill);
        let mut layers: Vec<Element<'static, Message>> = vec![row.into()];
        layers.extend(mark);
        let card = widget::container(widget::column::with_children(layers).width(Length::Fill))
            .class(design::surface(
                Some(design::raised),
                [design::RADIUS_M; 4],
                true,
            ))
            .width(Length::Fill);
        let source = if expanded {
            "Hide details"
        } else {
            "Show details"
        };
        let (target, menu_owner) = (self.target, owner.clone());
        let menu = move || {
            let command = |entry| RowCommand {
                target,
                row: &menu_owner,
                place,
                entry,
            };
            widget::menu::items(
                &HashMap::new(),
                vec![
                    widget::menu::Item::Button("Copy title", None, command(RowEntry::Copy)),
                    widget::menu::Item::Button(source, None, command(RowEntry::Toggle)),
                ],
            )
        };
        crate::ui_controls::owned(owner, crate::interaction::context_menu_lazy(card, menu))
    }

    /// The uniquely matching live agent this conversation started for a CLI
    /// spawn receipt, so a file or stdin prompt with no inline text can still
    /// display the daemon's task label instead of `"an agent"`.
    fn spawned_child(
        &self,
        reading: &Coordination,
    ) -> Option<&crate::agent_execution::children::Child> {
        let needle = reading
            .outcome
            .run
            .as_ref()
            .map(|run| run.agent.trim())
            .filter(|id| id.len() >= 8)?
            .to_ascii_lowercase();
        let mut matches = self.activity.children.iter().filter(|child| {
            let full = child.agent.to_string();
            full == needle || full.starts_with(&needle)
        });
        let found = matches.next()?;
        matches.next().is_none().then_some(found)
    }

    fn spawn_row(&self, step: &Step, spawn: &Spawn, status: ToolStatus, output: &str) -> Row {
        let reading = &step.reading;
        let listed = match reading.subagents.as_slice() {
            [id] => self.subagent(id),
            _ => None,
        };
        let spawned = reading.cli.then(|| self.spawned_child(reading)).flatten();
        // The agent is named as its tab names it: by its name, else its task,
        // else its type, which then follows it where the task would.
        let cli_label = reading.cli.then(|| {
            let agent = spawn.agents.first();
            let inline_name = agent.map_or("", |agent| agent.name.as_str());
            let name = if crate::names::normalize_card_name(inline_name).is_some() {
                inline_name
            } else {
                spawned
                    .and_then(|child| child.name.as_deref())
                    .unwrap_or(inline_name)
            };
            let prompt = agent
                .and_then(|agent| agent.prompt.inline())
                .or_else(|| spawned.and_then(|child| child.task.as_deref()));
            crate::agent_execution::agent_label_parts(name, prompt)
        });
        // An agent started without a name goes by its task, which can run
        // far longer than a name; it is cut as a native agent's task is, so
        // its destination still shows beside it.
        let named_by_task = reading.cli
            && spawn
                .agents
                .first()
                .and_then(|agent| crate::names::normalize_card_name(&agent.name))
                .is_none()
            && spawned
                .and_then(|child| child.name.as_deref())
                .and_then(crate::names::normalize_card_name)
                .is_none();
        let (label, (shown, tag)) = if let Some((label, _)) = &cli_label {
            let shown = if named_by_task {
                row_name(label)
            } else {
                label.clone()
            };
            (label.clone(), (shown, String::new()))
        } else {
            match listed {
                Some(agent) => (
                    self.child_label(agent, usize::MAX).into_owned(),
                    self.row_agent_name(agent),
                ),
                None => {
                    let label = started(spawn);
                    let shown = row_name(&label);
                    (label, (shown, String::new()))
                }
            }
        };
        let placed = reading
            .cli
            .then_some(reading.outcome.run.as_ref())
            .flatten()
            .and_then(|run| run.placed_in.as_ref());
        // A channel titled for the task the row already names the agent by
        // is only another channel; naming it would repeat the task.
        let destination = placed.map(|placed| match &placed.title {
            Some(title) if !(named_by_task && *title == label) => {
                format!("in channel “{title}”")
            }
            _ => "in another channel".to_owned(),
        });
        let mut agent_type = None;
        let mut preview = if let Some((_, task)) = &cli_label {
            task.clone().unwrap_or_default()
        } else {
            match spawn.agents.as_slice() {
                [agent] => {
                    let kind = agent.kind.trim();
                    // An agent named only by its type, numbered or not,
                    // does not repeat it. Names read as their words.
                    let plain_kind = reasoning::one_line(kind);
                    let named_by_type = plain_kind == label.as_str()
                        || listed.is_some_and(|agent| self.child_name(agent) == plain_kind);
                    agent_type = (!kind.is_empty() && !named_by_type)
                        .then(|| AgentType::of(self.session.launch.provider, &plain_kind));
                    String::new()
                }
                agents => agents
                    .iter()
                    .map(|agent| {
                        started(&Spawn {
                            agents: vec![agent.clone()],
                            ..Spawn::default()
                        })
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
            }
        };
        if let Some(destination) = &destination {
            let duplicate_task = placed
                .and_then(|placed| placed.title.as_deref())
                .is_some_and(|title| {
                    // The channel was named for the task, as a new one is, or
                    // given the line the agent goes by or its whole first line.
                    spawn
                        .agents
                        .first()
                        .and_then(|agent| agent.prompt.inline())
                        .is_some_and(|task| {
                            crate::workspace_model::request_title(task).as_deref() == Some(title)
                                // As a build from before short forms were cut
                                // named it.
                                || crate::workspace_model::channel_title_from_prompt(task)
                                    .as_deref()
                                    == Some(title)
                                || task
                                    .trim()
                                    .lines()
                                    .next()
                                    .and_then(crate::names::normalize_card_name)
                                    .as_deref()
                                    == Some(title)
                        })
                });
            preview = if preview.is_empty() || duplicate_task {
                destination.clone()
            } else {
                format!("{destination} · {preview}")
            };
        }
        let observed_model = listed
            .filter(|_| !reading.cli)
            .and_then(|agent| agent.model.as_deref());
        let mut full: Vec<String> = step
            .plain
            .said
            .iter()
            .filter(|prompt| !prompt.is_empty())
            .cloned()
            .collect();
        if let Some(destination) = &destination {
            full.insert(0, destination.clone());
        }
        let run = reading.outcome.run.as_ref();
        // A launch refused before its agent ran, such as one past the
        // provider's limit of agents at once: there is no agent to open, and
        // the row's detail shows why in its tool call. The CLI names the
        // agent it started; a native agent that started is listed. A listed
        // one without its steps ran all the same: only the newest agents
        // keep theirs. One the person denied never ran.
        let unstarted = match status {
            _ if reading.cli => {
                matches!(status, ToolStatus::Failed | ToolStatus::Denied) && run.is_none()
            }
            ToolStatus::Failed | ToolStatus::Stopped => {
                listed.is_none() && self.reached_no_agent(reading)
            }
            ToolStatus::Denied => listed.is_none_or(|agent| agent.items.is_empty()),
            _ => false,
        };
        // An agent that never started runs on nothing.
        let runs_on = if unstarted {
            Vec::new()
        } else {
            let catalogs = self.model_catalogs.borrow();
            let fallback_provider = spawned
                .map(|child| child.provider)
                .unwrap_or(self.session.launch.provider);
            let provider_raw = spawn.provider.trim();
            let effective_provider = if provider_raw.is_empty() {
                Some(fallback_provider)
            } else {
                Provider::from_program(provider_raw)
            };
            let own_models = if effective_provider == Some(self.session.launch.provider) {
                self.snapshot.models.as_slice()
            } else {
                &[]
            };
            runs_on_with(
                spawn,
                observed_model,
                &catalogs,
                own_models,
                Some(fallback_provider),
            )
        };
        let details = spawn_details(reading, spawn, &runs_on);
        if !details.is_empty() {
            full.push(details);
        }
        let background = self.background_state(step);
        // The agent's glyph leads whatever its state, which the trailing
        // mark tells, once.
        let glyph = Icon::Agent;
        // Use the observed task state while a native launch tool is still
        // settling, but keep an explicit launch failure visible.
        let observed = background.filter(|_| match status {
            // A launch that waits says how its own call goes. Once that has
            // ended, so has the agent, unless a message set it to work again.
            ToolStatus::Running => !spawn.waits,
            ToolStatus::Succeeded => !spawn.waits || self.listed_subagents(step).any(turn::at_work),
            _ => false,
        });
        // While the agent it started is at it, the row says what is going
        // on, as a running step's does; once it is done, what the step did.
        let at_work = match observed {
            Some(state) => matches!(
                state,
                BackgroundState::Working
                    | BackgroundState::Waiting
                    | BackgroundState::OnBackgroundWork(_)
            ),
            None => status == ToolStatus::Running && spawn.waits,
        };
        let state = match observed {
            Some(state) => state.status(),
            None => match status {
                ToolStatus::Running if spawn.waits => RowStatus::live("Working").quiet(),
                ToolStatus::Running => RowStatus::live("Starting"),
                ToolStatus::Stopped => {
                    RowStatus::plain("Stopped", disclosure::Mark::Stopped).quiet()
                }
                // The person refused it: a settled answer, marked as its
                // tab marks it, rather than a failure. The row says so in
                // words too, as nothing else in it says why it didn't start.
                ToolStatus::Denied => RowStatus {
                    detail: Some(failure(reading, output).to_owned()).filter(|why| !why.is_empty()),
                    quiet: false,
                    ..BackgroundState::Denied.status()
                },
                // The verb says it: the agent never started. The detail
                // says why, or that nothing does, rather than open empty.
                ToolStatus::Failed if unstarted => RowStatus {
                    detail: Some(match failure(reading, output) {
                        "" => NO_REASON.to_owned(),
                        why => why.to_owned(),
                    }),
                    ..RowStatus::error("")
                },
                ToolStatus::Failed => match left_run(reading) {
                    Some(run) => after_wait(run, reading),
                    None => RowStatus {
                        detail: Some(failure(reading, output).to_owned())
                            .filter(|why| !why.is_empty()),
                        ..RowStatus::error("Failed").quiet()
                    },
                },
                // Completing the launch does not complete the agent it left
                // running: say how it stands, or, where nothing tells, only
                // that it was accepted. Other providers' launches don't say
                // whether they waited.
                _ if !spawn.waits
                    && (reading.cli
                        || matches!(
                            self.session.launch.provider,
                            Provider::Claude | Provider::Codex
                        )) =>
                {
                    match run {
                        Some(run) => run_status(run),
                        None => RowStatus::plain("Launch accepted", disclosure::Mark::Pending),
                    }
                }
                // A provider's own agent has no state in its result: the
                // call that waited on it has ended, and so has the agent.
                _ => run
                    .filter(|run| reading.cli || run.state.is_some())
                    .map_or_else(
                        || RowStatus::plain("Finished", disclosure::Mark::Finished).quiet(),
                        run_status,
                    ),
            },
        };
        let open = if reading.cli {
            run.filter(|run| !run.agent.is_empty())
                .map(|run| Opens::Agent(run.agent.clone()))
        } else {
            listed
                .filter(|_| !unstarted)
                .map(|agent| Opens::Subagent(agent.id.clone()))
        };
        // What it reported is in the open detail, and in the agent's
        // transcript; where there is no agent to open, the tooltip gives it
        // too.
        // A refused launch's report is only the reason it already gives.
        if open.is_none() && !unstarted {
            full.extend(step.plain.collected(reading));
        }
        Row {
            place: step.place,
            glyph,
            verb: match status {
                _ if at_work => "Running",
                _ if !unstarted => "Started",
                ToolStatus::Denied | ToolStatus::Stopped => "Didn't start",
                _ => "Couldn't start",
            }
            .into(),
            label,
            shown,
            tag,
            preview,
            quoted: false,
            agent_type,
            full: full.join("\n\n"),
            runs_on: runs_on.join(" · "),
            reply: None,
            state,
            // A started agent's time, not its launch's, or none at all.
            elapsed: listed
                .filter(|_| !unstarted)
                .map(|agent| view::agent_elapsed(agent, &self.shared_source_clock)),
            several: open.is_none() && self.listed_subagents(step).nth(1).is_some(),
            open,
            copy: if spawn
                .agents
                .iter()
                .any(|agent| agent.prompt.inline().is_some())
            {
                "Copy prompt"
            } else {
                "Copy tool call"
            },
        }
    }

    /// Whether a native launch that did not go through, and whose agent is
    /// not listed, is known to have started none.
    fn reached_no_agent(&self, reading: &Coordination) -> bool {
        match (self.session.launch.provider, reading.subagents.as_slice()) {
            // These list every agent of the conversation that starts, by the
            // call that made it. One made inside another agent is in no list,
            // and a long list has dropped its oldest finished agents.
            (Provider::Claude | Provider::Antigravity, [call]) => {
                self.snapshot.subagents.len() < WHOLE_AGENT_LIST
                    && !self.agent_addresses.values().any(|known| known == call)
                    && !self
                        .snapshot
                        .subagents
                        .iter()
                        .any(|agent| agent.items.iter().any(|item| item.id == *call))
            }
            // Codex records the agents a launch reached.
            _ => reading.output_is_agent_states() && reading.subagents.is_empty(),
        }
    }

    /// One coordination row, drawn as a step's row is: its glyph, its
    /// words, how it stands beside its time, and the disclosure arrow.
    fn row_view<'a>(&self, item: &chat::Item, row: &Row, expanded: bool) -> Element<'a, Message> {
        let (tip, name) = row.described();
        let elapsed = row
            .elapsed
            .clone()
            .unwrap_or_else(|| disclosure::item_elapsed(item, &self.shared_source_clock));
        let trailing = row.state.trailing(elapsed);
        // The time, as a step's accessible name ends with it.
        let name = match trailing
            .elapsed
            .as_ref()
            .and_then(disclosure::Elapsed::static_text)
        {
            Some(elapsed) => format!("{name} · {elapsed}"),
            None => name,
        };
        // Open, the whole of what came back is beneath the row.
        let reply = row.reply.as_ref().filter(|_| !expanded);
        let name = match reply {
            Some(reply) => format!("{name} · {}: {}", reply.verb, reply.preview),
            None => name,
        };
        let owner = self.row_target(item);
        let line = disclosure::row_beneath(
            row.headline(),
            name,
            row.glyph,
            (row.state.tone == Tone::Error).then_some(ToolStatus::Failed.into()),
            trailing,
            Some(expanded),
            Some(self.step_toggle(item, row.place)),
            reply.map(reply_line),
        );
        let line = crate::interaction::tooltip(line, tip);
        let source = if expanded {
            "Hide details"
        } else {
            "Show details"
        };
        let (target, menu_owner, copy, place, opens) = (
            self.target,
            owner.clone(),
            row.copy,
            row.place,
            row.open.clone(),
        );
        let menu = move || {
            let command = |entry| RowCommand {
                target,
                row: &menu_owner,
                place,
                entry,
            };
            let mut entries = vec![
                widget::menu::Item::Button(copy, None, command(RowEntry::Copy)),
                widget::menu::Item::Button(source, None, command(RowEntry::Toggle)),
            ];
            if let Some(opens) = &opens {
                entries.push(widget::menu::Item::Button(
                    opens.label(),
                    None,
                    command(RowEntry::Open(opens)),
                ));
            }
            widget::menu::items(&HashMap::new(), entries)
        };
        crate::ui_controls::owned(owner, crate::interaction::context_menu_lazy(line, menu))
    }

    /// What a row's open detail says first: how its step went, in a
    /// sentence, and the way into the agent or session it reached.
    fn outcome_view(&self, row: &Row) -> Option<Element<'static, Message>> {
        // What the agent it started runs on goes on from how it went, as
        // "Finished · gpt-5 · low effort".
        let told = [row.state.told(), row.runs_on.clone()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        if told.is_empty() && row.open.is_none() {
            return None;
        }
        let mut cells: Vec<Element<'static, Message>> = Vec::new();
        cells.push(if told.is_empty() {
            widget::Space::new().width(Length::Fill).into()
        } else {
            design::caption(told)
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .width(Length::Fill)
                .into()
        });
        // Named, as the detail of a command that reached several agents
        // holds a way into each.
        if let Some(opens) = &row.open {
            cells.push(
                crate::ui_controls::button::link(
                    crate::ui_controls::fade_text(format!("Open {}", row.label))
                        .limit("Open ".len() + OPEN_LABEL_CHARS),
                )
                .name(open_name(&row.label))
                .on_press(action(opens.action(self.target)))
                .into(),
            );
        }
        Some(
            widget::row::with_children(cells)
                .spacing(step::GAP_S)
                .align_y(Alignment::Center)
                .width(Length::Fill)
                .into(),
        )
    }

    /// The row a group of messages folds into: how many went to whom, the
    /// words they share or whom they went to, and how they stand, drawn as
    /// each message's own row is, its disclosure arrow showing or hiding
    /// the messages. `None` while a step is not yet read as a message.
    pub(super) fn message_run_row(
        &self,
        turn: &turn::Turn,
        open: bool,
        toggle: Action,
    ) -> Option<Element<'static, Message>> {
        let cache = self.presentation_cache();
        let items = self.step_items();
        let sent = turn
            .steps
            .iter()
            .map(|placed| {
                let item = items.get(placed.index)?;
                Some((
                    &**item,
                    cache.get(self.cache_key(item))?.coordination.as_deref()?,
                ))
            })
            .collect::<Option<Vec<_>>>()?;
        let sent = sent.iter().flat_map(|&(item, coordinated)| {
            coordinated.steps().iter().map(move |step| (item, step))
        });
        let run = MessageRun::of(sent, &|id| self.listed_agent_name(id))?;
        // The messages' time together, as a strip of steps counts its own.
        let elapsed = if turn.running {
            turn.started_at()
                .map(|start_ms| disclosure::Elapsed::live(start_ms, self.shared_source_clock()))
        } else {
            turn.duration_label(0).map(disclosure::Elapsed::Static)
        };
        let button = disclosure::row_named(
            run.headline(),
            run.line(),
            Icon::Send,
            run.status,
            run.state.trailing(elapsed),
            Some(open),
            Some(toggle),
        );
        let row = crate::interaction::tooltip(button, run.tip());
        // As each message's row does: copy the words they share, and show
        // or hide the messages.
        let first = self.row_target(items.get(turn.steps.first()?.index)?);
        let (target, key, shared) = (self.target, turn.key.clone(), run.full.is_some());
        let shows = if open {
            "Hide messages"
        } else {
            "Show messages"
        };
        let menu = move || {
            let command = |copy| RunCommand {
                target,
                key: &key,
                first: &first,
                copy,
            };
            let mut entries = Vec::new();
            if shared {
                entries.push(widget::menu::Item::Button(
                    "Copy message",
                    None,
                    command(true),
                ));
            }
            entries.push(widget::menu::Item::Button(shows, None, command(false)));
            widget::menu::items(&HashMap::new(), entries)
        };
        Some(crate::interaction::context_menu_lazy(row, menu))
    }

    /// How the agents a step started are doing now, for as long as this
    /// conversation tracks them.
    fn background_state(&self, step: &Step) -> Option<BackgroundState<'_>> {
        if step.reading.cli || !matches!(step.reading.kind, Kind::Spawn(_)) {
            return None;
        }
        let (agents, unloaded): (Vec<&chat::Subagent>, Vec<_>) = self
            .listed_subagents(step)
            .partition(|agent| agent.unloaded().is_none());
        let unloaded = unloaded.first().and_then(|agent| agent.unloaded());
        let any = |wanted: ToolStatus| agents.iter().any(|agent| agent.status == wanted);
        if agents.is_empty() && unloaded.is_none() {
            None
        } else if agents
            .iter()
            .any(|agent| agent.status == ToolStatus::Running && agent.waiting)
        {
            Some(BackgroundState::Waiting)
        } else if any(ToolStatus::Running) {
            Some(BackgroundState::Working)
        } else if any(ToolStatus::Waiting) {
            // One agent's work can be named; several agents' are their own.
            let mut waiting = agents
                .iter()
                .filter(|agent| agent.status == ToolStatus::Waiting);
            let work = match (waiting.next(), waiting.next()) {
                (Some(agent), None) => self.agent_work.get(&agent.id),
                _ => None,
            };
            Some(BackgroundState::OnBackgroundWork(work))
        } else if any(ToolStatus::Failed) {
            Some(BackgroundState::Failed)
        } else if any(ToolStatus::Stopped) {
            Some(BackgroundState::Stopped)
        } else if any(ToolStatus::Denied) {
            // As its tab and report say it.
            Some(BackgroundState::Denied)
        } else if any(ToolStatus::Ended) {
            Some(BackgroundState::Ended)
        } else if let Some(unloaded) = unloaded {
            Some(BackgroundState::Unloaded(unloaded))
        } else {
            Some(BackgroundState::Finished)
        }
    }

    /// What a step's open detail draws: how it went and the way into the
    /// agent it reached, as `row` says them, then the message or prompts in
    /// full, formatted, and what came back. A refused message has no
    /// transcript to read it in, and an answer to a question is its
    /// outcome, so neither is left to the tool call's raw text.
    fn step_detail_rows(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        step: &Step,
        row: Option<&Row>,
        settings: markdown::Settings,
    ) -> Vec<Element<'static, Message>> {
        let mut rows: Vec<_> = row
            .and_then(|row| self.outcome_view(row))
            .into_iter()
            .collect();
        let detail = self.coordination_step_detail(item, cached, step, settings);
        if detail.is_empty() && rows.is_empty() {
            // Why it failed, where nothing else says.
            let (status, output) = reported(item, step);
            let said = match status {
                ToolStatus::Failed | ToolStatus::Stopped | ToolStatus::Denied => {
                    failure(&step.reading, output)
                }
                _ => "",
            };
            if !said.is_empty() {
                rows.push(design::caption(said.to_owned()).into());
            }
        }
        rows.extend(detail);
        rows.extend(self.folded_report_block(item, step, settings));
        rows
    }

    /// What one step draws in its item's open detail: the message or
    /// prompts in full, formatted, and what came back.
    fn coordination_step_detail(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        step: &Step,
        settings: markdown::Settings,
    ) -> Vec<Element<'static, Message>> {
        let mut rows = Vec::new();
        match &step.reading.kind {
            Kind::Message(message) => rows.extend(self.text_block(
                item,
                cached,
                &step.part("body"),
                &message.body,
                step.prompts.first().and_then(Option::as_ref),
                "Show full message",
                settings,
            )),
            Kind::Spawn(spawn) => {
                if let Some(brief) = &step.brief {
                    rows.push(self.folded_markdown(
                        item,
                        cached,
                        &step.part("brief"),
                        brief,
                        "Show shared brief",
                        settings,
                        design::raised,
                    ));
                }
                let several = spawn.agents.len() > 1;
                for (index, (agent, prompt)) in spawn.agents.iter().zip(&step.prompts).enumerate() {
                    if several {
                        let title = [&agent.name, &agent.description, &agent.kind]
                            .into_iter()
                            .map(|part| part.trim())
                            .filter(|part| !part.is_empty())
                            .map(reasoning::one_line)
                            .collect::<Vec<_>>()
                            .join(" · ");
                        if !title.is_empty() {
                            rows.push(design::caption(title).into());
                        }
                    }
                    rows.extend(self.text_block(
                        item,
                        cached,
                        &step.part(&format!("prompt-{index}")),
                        &agent.prompt,
                        prompt.as_ref(),
                        "Show full prompt",
                        settings,
                    ));
                }
            }
            Kind::Plan(plan) => {
                match step.prompts.first().and_then(Option::as_ref) {
                    Some(content) => rows.push(self.folded_markdown(
                        item,
                        cached,
                        &step.part("plan"),
                        content,
                        "Show full plan",
                        settings,
                        design::raised,
                    )),
                    None => rows.push(
                        design::caption(if item.content.status() == Some(ToolStatus::Running) {
                            "The plan waits for your answer at the end of the chat."
                        } else {
                            "The plan wasn't kept with this chat."
                        })
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .into(),
                    ),
                }
                if let Some(PlanAnswer::KeptPlanning(feedback)) = &plan.answer
                    && !feedback.is_empty()
                    && let Some(feedback) = step.answers.last()
                {
                    rows.push(self.answer_block(
                        item,
                        cached,
                        &step.part("feedback"),
                        "What should change".to_owned(),
                        feedback,
                        settings,
                    ));
                }
            }
            Kind::Artifact(_) | Kind::Act(_) => {}
        }
        rows.extend(self.arrived(item, cached, step, "From", settings));
        if draws_result(item, &step.reading, true)
            && let Some(result) = step.run_result()
        {
            rows.push(self.answer_block(
                item,
                cached,
                &step.part("result"),
                "Result".to_owned(),
                result,
                settings,
            ));
        }
        rows
    }

    /// The report the agent `item` started came back with when it ended,
    /// which came back as a message of its own and folds into the launch,
    /// where `step` started it and gave no result of its own, and its
    /// presentation. An agent that ended with nothing to report says how it
    /// ended on its row.
    fn step_report(&self, item: &chat::Item, step: &Step) -> Option<(&chat::Item, &CachedItem)> {
        if !matches!(step.reading.kind, Kind::Spawn(_))
            || step
                .reading
                .outcome
                .run
                .as_ref()
                .is_some_and(|run| !run.result.is_empty())
        {
            return None;
        }
        self.folded_report(item).filter(|(report, _)| {
            matches!(
                &report.content,
                ItemContent::Delivery {
                    kind: chat::DeliveryKind::Report,
                    body,
                    ..
                } if !body.trim().is_empty()
            )
        })
    }

    /// The start of what came back to `item`'s `step`, which its closed row
    /// shows beneath its words, so that a reader sees an agent has answered
    /// without opening each row: what the agent it started reported, the
    /// result of the run it waited on, or the last answer it collected. The
    /// open detail holds each whole. A step that did not go through, as one
    /// denied, stopped or failed, came back with why, which its row already
    /// says, not with an answer: only a step that `succeeded` previews what
    /// it holds, where nothing reported back since.
    fn reply(&self, item: &chat::Item, step: &Step, succeeded: bool) -> Option<Reply> {
        let verb = match step.reading.kind {
            Kind::Spawn(_) => "reported",
            Kind::Message(_) => "answered",
            Kind::Plan(_) | Kind::Artifact(_) | Kind::Act(_) => return None,
        };
        let preview = one_line_of(self.replied(item, step, succeeded)?);
        (!preview.is_empty()).then_some(Reply { verb, preview })
    }

    /// Holds the line a result would add to a step the reader has in view
    /// without one: it would push down the text they are reading. It is let
    /// go once they have moved on, opened the row, or gone to the end, which
    /// moves as the conversation grows anyway. Until then the row's mark says
    /// that the step is done, and opening it shows the result.
    ///
    /// Called with the conversation as it was drawn, before what is new, and
    /// as rows that wait leave the reader's view.
    pub(in crate::app) fn hold_results_in_view(&mut self) {
        // Rows that lost their presentation do not say what they showed.
        if self.presentation_evicted {
            return;
        }
        let mut held = HashMap::new();
        if !self.scroll_memory.follows_end() {
            let reading = self.scroll_memory.reading_rows(None);
            for item in &self.snapshot.items {
                let ran = matches!(
                    item.content,
                    ItemContent::Tool { .. } | ItemContent::Command { .. }
                );
                if !ran || !reading.contains(&item.id) {
                    continue;
                }
                let places = self.steps_without_result(item);
                if !places.is_empty() {
                    held.insert(item.id.clone(), places);
                }
            }
        }
        self.scroll_memory.await_leaving(held.keys().cloned());
        if self.held_results == held {
            return;
        }
        let before = std::mem::replace(&mut self.held_results, held.into());
        let mut dirty = self.dirty_transcript_items.borrow_mut();
        for (index, item) in self.snapshot.items.iter().enumerate() {
            if before.contains_key(&item.id)
                && before.get(&item.id) != self.held_results.get(&item.id)
            {
                dirty.mark_item(index);
            }
        }
    }

    /// The places of `item`'s steps that something may yet come back to, and
    /// whose rows show nothing that did.
    fn steps_without_result(&self, item: &chat::Item) -> Vec<Option<usize>> {
        let cached = self
            .cache
            .get(super::row_cache_key(&self.parent_cache_keys, item));
        let Some(coordinated) = cached.and_then(|cached| cached.coordination.as_deref()) else {
            // Its call changed, and is being read again: what waited does
            // still.
            return self.held_results.get(&item.id).cloned().unwrap_or_default();
        };
        coordinated
            .steps()
            .iter()
            .filter(|step| match step.reading.kind {
                Kind::Spawn(_) | Kind::Message(_) => {
                    self.result_held(item, step)
                        || (!self.reports.contains_key(&item.id)
                            && self
                                .came_back(item, step, step_succeeded(item, step))
                                .is_none())
                }
                Kind::Plan(_) | Kind::Artifact(_) | Kind::Act(_) => false,
            })
            .map(|step| step.place)
            .collect()
    }

    /// Whether what came back to `step` waits for the reader to move on.
    fn result_held(&self, item: &chat::Item, step: &Step) -> bool {
        self.held_results
            .get(&item.id)
            .is_some_and(|places| places.contains(&step.place))
    }

    /// Whether `item`'s row leaves out something that came back, which it
    /// shows once [`Self::hold_results_in_view`] lets go.
    pub(super) fn holds_back(&self, item: &chat::Item, coordinated: &Coordinated) -> bool {
        self.held_results.contains_key(&item.id)
            && coordinated.steps().iter().any(|step| {
                self.result_held(item, step)
                    && self
                        .came_back(item, step, step_succeeded(item, step))
                        .is_some()
            })
    }

    /// The words [`Self::reply`] previews.
    fn replied<'s>(
        &'s self,
        item: &chat::Item,
        step: &'s Step,
        succeeded: bool,
    ) -> Option<&'s str> {
        if self.result_held(item, step) {
            return None;
        }
        self.came_back(item, step, succeeded)
    }

    /// What came back to `step`, shown or held back.
    fn came_back<'s>(
        &'s self,
        item: &chat::Item,
        step: &'s Step,
        succeeded: bool,
    ) -> Option<&'s str> {
        match self.step_report(item, step) {
            Some((_, reported)) => reported.message_preview.as_deref(),
            None if !succeeded => None,
            None => [&step.plain.result]
                .into_iter()
                .chain(step.plain.answers.last())
                .map(String::as_str)
                .find(|said| !said.trim().is_empty()),
        }
    }

    /// How tall `item`'s card is before it is laid out: a row for each step
    /// its command took, and the line beneath each closed one that shows
    /// what came back.
    pub(super) fn card_estimate(
        &self,
        item: &chat::Item,
        coordinated: Option<&Coordinated>,
    ) -> f32 {
        let Some(coordinated) = coordinated else {
            return view::timeline_row();
        };
        coordinated
            .steps()
            .iter()
            .map(|step| {
                let replied = matches!(step.reading.kind, Kind::Spawn(_) | Kind::Message(_))
                    && !self.step_open(item, step.place)
                    && self
                        .replied(item, step, step_succeeded(item, step))
                        .is_some();
                view::timeline_row() + if replied { design::line_caption() } else { 0.0 }
            })
            .sum()
    }

    /// What the agent `item` started reported when it ended, which came
    /// back as a message of its own and folds into the launch's detail,
    /// where `step` gave no result of its own.
    fn folded_report_block(
        &self,
        item: &chat::Item,
        step: &Step,
        settings: markdown::Settings,
    ) -> Option<Element<'static, Message>> {
        if let Some((_, reported)) = self.step_report(item, step) {
            // Its body is parsed once the row first opens on it.
            let body = if reported.document.is_none() && !reported.placeholder {
                design::caption("Loading report…").into()
            } else {
                prose::view_on(
                    reported,
                    settings,
                    self.target,
                    self.find.as_deref(),
                    design::sunken,
                )
            };
            let report_part = step.part(REPORT_PART);
            return Some(self.captioned_block(
                "Result".to_owned(),
                self.folded(item, &report_part, body, "Show more", design::sunken),
            ));
        }
        None
    }

    /// A message's or a prompt's text, folded to its opening when long.
    /// `None` for an empty one, as Codex records a call it replays.
    fn text_block(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        part: &str,
        text: &Text,
        content: Option<&markdown::Content>,
        unfold: &'static str,
        settings: markdown::Settings,
    ) -> Option<Element<'static, Message>> {
        Some(match (text, content) {
            (Text::Inline(text), _) if text.trim().is_empty() => return None,
            (Text::Inline(_), Some(content)) => self.folded_markdown(
                item,
                cached,
                part,
                content,
                unfold,
                settings,
                design::raised,
            ),
            (Text::File(path), _) => design::caption(format!("The contents of {path}")).into(),
            _ => design::caption("Read from standard input, which the chat doesn't show").into(),
        })
    }

    /// Markdown folded to its opening until the reader opens it. `part` keeps
    /// each fold of one card apart.
    fn folded_markdown(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        part: &str,
        content: &markdown::Content,
        unfold: &'static str,
        settings: markdown::Settings,
        surface: fn(&cosmic::Theme) -> iced::Color,
    ) -> Element<'static, Message> {
        let body = prose::content_view(
            cached,
            content,
            settings,
            self.target,
            self.find.as_deref(),
            surface,
        );
        self.folded(item, part, body, unfold, surface)
    }

    /// `body` folded to its opening until the reader opens it, as `part` of
    /// `item`'s row.
    fn folded(
        &self,
        item: &chat::Item,
        part: &str,
        body: Element<'static, Message>,
        unfold: &'static str,
        surface: fn(&cosmic::Theme) -> iced::Color,
    ) -> Element<'static, Message> {
        let open = self.row_part_unfolded(item, part);
        let label = if open { "Show less" } else { unfold }.to_owned();
        let toggle = disclosure::row(
            label.clone(),
            label,
            Icon::Chat,
            None,
            None,
            Some(open),
            Some(Action::Unfold(
                self.target,
                self.row_target(item),
                part.to_owned(),
            )),
        );
        fold::fold(
            body,
            toggle,
            !open,
            view::DELIVERY_FOLDED_HEIGHT,
            step::GAP_S,
            surface,
        )
    }

    /// Each message the step printed as having arrived, captioned with
    /// `heading` and its sender.
    pub(super) fn arrived(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        step: &Step,
        heading: &str,
        settings: markdown::Settings,
    ) -> Vec<Element<'static, Message>> {
        step.reading
            .outcome
            .messages
            .iter()
            .zip(&step.answers)
            .enumerate()
            .map(|(index, (message, content))| {
                // An agent this conversation lists, as Codex addresses a
                // wait's answers, goes by its own name.
                let from = self
                    .listed_agent_name(&message.from)
                    .unwrap_or_else(|| message.from.clone());
                self.answer_block(
                    item,
                    cached,
                    &step.part(&format!("answer-{index}")),
                    format!("{heading} {from}"),
                    content,
                    settings,
                )
            })
            .collect()
    }

    /// An answer or a result, set under its own caption. `part` keeps its
    /// fold apart from the card's others.
    fn answer_block(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        part: &str,
        caption: String,
        content: &markdown::Content,
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        self.captioned_block(
            caption,
            self.folded_markdown(
                item,
                cached,
                part,
                content,
                "Show more",
                settings,
                design::sunken,
            ),
        )
    }

    /// `body`, set under `caption` on a sunken surface.
    fn captioned_block(
        &self,
        caption: String,
        body: Element<'static, Message>,
    ) -> Element<'static, Message> {
        widget::container(
            widget::column::with_children(vec![
                widget::row::with_children(vec![
                    muted_glyph(Icon::Chat, design::COMPACT_ICON_SIZE),
                    design::caption(caption).into(),
                ])
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center)
                .into(),
                body,
            ])
            .spacing(step::GAP_XS),
        )
        .class(design::surface(
            Some(design::sunken),
            [design::RADIUS_M; 4],
            false,
        ))
        .padding([step::GAP_S as u16, step::GAP_M as u16])
        .width(Length::Fill)
        .into()
    }
}

#[cfg(test)]
mod identity_tests;
