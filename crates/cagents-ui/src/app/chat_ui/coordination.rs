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
            .prompts
            .iter_mut()
            .flatten()
            .chain(&mut step.brief)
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

    /// Every piece of Markdown the step draws.
    pub(super) fn contents(&self) -> impl Iterator<Item = &markdown::Content> {
        self.prompts
            .iter()
            .flatten()
            .chain(&self.brief)
            .chain(&self.answers)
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
                Act::Sessions => ("Listed", "live sessions".into()),
                Act::Whoami => ("Looked up", "this session".into()),
                Act::Inbox { waits: false } => ("Checked", "the inbox".into()),
                Act::Inbox { waits: true } => ("Waited for", "a message".into()),
                Act::Agents => ("Listed", "its agents".into()),
                Act::Status { agent } => ("Checked on", name(agent)),
                // Codex names the agents waited on only once the wait ends.
                Act::Wait { agents } if agents.is_empty() => ("Waited for", "agents".into()),
                Act::Wait { agents } => ("Waited for", names(agents)),
                Act::Requests { agent } => ("Read what", format!("{} is asking", name(agent))),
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

    /// As a row draws it: the name, cut to fit.
    fn shown(&self) -> String {
        Runtime::short_description(&self.plain(), LABEL_CHARS)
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
        OutboundKind::Report => named("the conversation that started it".into()),
        OutboundKind::Reply => named("a message".into()),
        _ if message.to == "parent" => named("the session that started it".into()),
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
        _ if message.to.contains(':') => named("another session".into()),
        _ if message.to.is_empty() => named("an agent".into()),
        _ => phrase(std::slice::from_ref(&message.to)),
    }
}

fn is_identifier(word: &str) -> bool {
    word.len() >= 4 && word.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// How `step` of `item` went, as its reading reports it, and what it
/// printed: the step's own part of the output where the item took several.
fn reported<'a>(item: &'a chat::Item, step: &Step) -> (ToolStatus, &'a str) {
    let reported = item.content.status().unwrap_or(ToolStatus::Succeeded);
    let output = match &item.content {
        ItemContent::Command { output, .. } | ItemContent::Tool { output, .. } => output.as_str(),
        _ => "",
    };
    let output = match &step.reading.sequence {
        // The output the step was read from; it only grows while the
        // command runs, so a range past its end reads as nothing yet.
        Some(sequence) => output.get(sequence.output.clone()).unwrap_or_default(),
        None => output,
    };
    (step.reading.status(reported), output)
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
            let gone = went(&state);
            each.push((recipient(message, reading, listed).plain(), state.clone()));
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
        // them, so the state's words go to how the rest stand; the tooltip
        // says which went to whom.
        let state = if status == Some(disclosure::Status::PartlyFailed) {
            rollup(
                states
                    .into_iter()
                    .filter(|state| state.tone != Tone::Error)
                    .collect(),
            )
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
/// one refused, denied or never run.
fn went(state: &RowStatus) -> bool {
    state.tone != Tone::Error && !matches!(state.text.as_ref(), "Denied" | "Not run")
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
        (ToolStatus::Failed | ToolStatus::Stopped, _) => RowStatus {
            detail: Some(failure(reading, output).to_owned()).filter(|why| !why.is_empty()),
            ..RowStatus::error("Not sent")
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
        Delivery::Inbox => "Left in that session's inbox",
        Delivery::Sent => "Sent",
    }
}

/// How a started agent's run stands, as a reader would say it.
pub(super) fn state_phrase(state: State) -> &'static str {
    match state {
        State::Accepted => "Accepted",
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

/// Why a step whose output went elsewhere is not known to have worked.
const HIDDEN: &str = "Its output was hidden, so nothing shows whether it went through.";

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

/// What a launch reported about the agent it started, for the row's tooltip:
/// only what was reported, as native children do not inherit the parent's
/// model merely because they share a provider.
fn spawn_details(reading: &Coordination, spawn: &Spawn, observed_model: Option<&str>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if reading.cli {
        parts.push("cagents agent".to_owned());
    } else if let [agent] = spawn.agents.as_slice()
        && !agent.kind.trim().is_empty()
    {
        parts.push(reasoning::one_line(&agent.kind).into_owned());
    }
    if !spawn.provider.is_empty() {
        parts.push(spawn.provider.clone());
    }
    if let Some(model) = observed_model
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .or_else(|| Some(spawn.model.trim()).filter(|model| !model.is_empty()))
    {
        parts.push(model.to_owned());
    }
    if !spawn.effort.is_empty() {
        parts.push(spawn.effort.clone());
    }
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

/// How many characters of a name that is not a listed agent's a row shows:
/// few enough that, in the narrowest chat pane, the status after it keeps
/// its place, and enough for "the conversation that started it". A listed
/// agent's name is bounded by [`ROW_NAME_CHARS`] instead.
pub(super) const LABEL_CHARS: usize = 32;

/// The part of a launch's row that holds what its agent reported, which find
/// unfolds where it matches.
pub(super) const REPORT_PART: &str = "report";

/// How much of a listed agent's name its row may show. The row fades it
/// where it runs short; this bounds only the text shaped for it.
const ROW_NAME_CHARS: usize = 80;

/// How much of an agent's name the way into it, in a row's detail, shows.
pub(super) const OPEN_LABEL_CHARS: usize = 40;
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

/// What an incoming message's row previews of it, prepared with the item
/// rather than in each frame: the start of its body, or `None` for any
/// other item and for a message with nothing to show.
pub(super) fn delivery_preview(content: &chat::ItemContent) -> Option<String> {
    let chat::ItemContent::Delivery {
        kind: chat::DeliveryKind::Message,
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
    let source = match markdown.char_indices().nth(4 * TIP_CHARS) {
        Some((end, _)) => &markdown[..end],
        None => markdown,
    };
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
    for event in Parser::new(source) {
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
            Self::Session(_) => "Open session",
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
        let kept = join(
            &self.verb,
            &(Runtime::short_description(&self.shown, LABEL_CHARS) + &self.tag),
        );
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
fn run_status(run: &Run) -> RowStatus {
    let Some(state) = run.state else {
        return RowStatus::plain("Launch accepted", disclosure::Mark::Pending);
    };
    let mut status = match state {
        State::Failed => RowStatus::error(state_phrase(state)).quiet(),
        State::Interrupted => RowStatus::warning(state_phrase(state)),
        State::Cancelled => RowStatus::warning(state_phrase(state)),
        State::Running => RowStatus::live(state_phrase(state)).quiet(),
        State::Accepted | State::Waiting => RowStatus::live(state_phrase(state)),
        State::Succeeded => {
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
            Action::Copy(self.target, self.first.clone(), CopyPart::Text)
        } else {
            Action::ToggleTurn(self.target, self.key.to_owned())
        })
    }
}

/// A glyph in the step rows' muted tone, at `size`: a row's lead at
/// [`design::LEADING_ICON_SIZE`], as a step row's, and its trailing arrow or a
/// caption's mark at [`design::COMPACT_ICON_SIZE`].
fn muted_glyph(icon: Icon, size: u16) -> Element<'static, Message> {
    crate::ui_controls::passive_icon(icon.handle(), size)
}

/// The transcript's own background, which a row's open detail sits on, so
/// a fold fades into it rather than into a card that is no longer there.
fn transcript_surface(theme: &cosmic::Theme) -> iced::Color {
    theme.current_container().base.into()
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
        let name = Self::short_description(&self.child_name(agent), ROW_NAME_CHARS);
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
        for ((step, row), page_head) in self.step_rows(item, coordinated).zip(page_heads.by_ref()) {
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
                        widget::column::with_children(vec![
                            step::hairline_divider(),
                            self.detail_with_actions(
                                item,
                                self.step_detail_rows(item, cached, step, Some(&row), settings),
                                row.place,
                            ),
                            step::hairline_divider(),
                        ])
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
                    detail.extend(self.call_fold(item, cached, settings));
                    children.push(step::hairline_divider());
                    children.push(self.detail_with_actions(item, detail, None));
                }
                _ => {
                    if let Some(call) = self.call_fold(item, cached, settings) {
                        children.push(
                            widget::container(call)
                                .padding(
                                    iced::Padding::from([step::GAP_XS, step::GAP_M])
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

    /// Whether a card of several steps has a step open that its item's
    /// detail does not count, or counts one open that none is. The item's
    /// detail is open while any of its steps is, as a one-step card's is
    /// while its row is: that is what prepares the call the open steps fold
    /// beneath them and keeps their group open around them.
    pub(super) fn steps_open_differ(&self, item: &chat::Item) -> bool {
        let Some(coordinated) = self
            .coordination_for(item)
            .filter(|coordinated| coordinated.is_card() && coordinated.steps().len() > 1)
        else {
            return false;
        };
        let open = coordinated
            .steps()
            .iter()
            .any(|step| self.step_open(item, step.place));
        open != self.row_expanded(item)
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
    ) -> Option<Element<'static, Message>> {
        let label = match item.content {
            ItemContent::Command { .. } => "Command",
            ItemContent::Tool { .. } => "Tool call",
            _ => return None,
        };
        let open = self.row_part_unfolded(item, CALL_PART);
        let body = self.raw_detail(item, cached, settings);
        if body.is_empty() {
            return None;
        }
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
        let body: Element<'static, Message> = if open {
            widget::column::with_children(body)
                .spacing(space::S)
                .width(Length::Fill)
                .into()
        } else {
            widget::Space::new().into()
        };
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
            let row = row.map(|row| match unreached {
                Some(state) => Row { state, ..row },
                None => row,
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
        let refused = status == ToolStatus::Failed && reading.outcome.receipt.is_none();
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
            shown: Self::short_description(&plan.title, LABEL_CHARS),
            tag: String::new(),
            preview,
            quoted: false,
            agent_type: None,
            full: said.trim().to_owned(),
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
            shown: Self::short_description(&label, LABEL_CHARS),
            full: String::new(),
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
            shown: Self::short_description(&title, LABEL_CHARS),
            label: title.clone(),
            tag: String::new(),
            preview,
            quoted: false,
            agent_type: None,
            full: title,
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

    fn spawn_row(&self, step: &Step, spawn: &Spawn, status: ToolStatus, output: &str) -> Row {
        let reading = &step.reading;
        let listed = match reading.subagents.as_slice() {
            [id] => self.subagent(id),
            _ => None,
        };
        // The agent is named as its tab names it: by its name, else its task,
        // else its type, which then follows it where the task would.
        let cli_label = reading.cli.then(|| {
            let agent = spawn.agents.first();
            crate::agent_execution::agent_label_parts(
                agent.map_or("", |agent| agent.name.as_str()),
                agent.and_then(|agent| agent.prompt.inline()),
            )
        });
        // An agent started without a name goes by its task, which can run
        // far longer than a name; it is cut as a native agent's task is, so
        // its destination still shows beside it.
        let named_by_task = reading.cli
            && spawn
                .agents
                .first()
                .and_then(|agent| crate::names::normalize_card_name(&agent.name))
                .is_none();
        let (label, (shown, tag)) = if let Some((label, _)) = &cli_label {
            let shown = if named_by_task {
                Self::short_description(label, LABEL_CHARS)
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
                    let shown = Self::short_description(&label, LABEL_CHARS);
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
                            crate::workspace_model::channel_title_from_prompt(task).as_deref()
                                == Some(title)
                                || crate::agent_execution::task_line(task).as_deref() == Some(title)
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
        let details = spawn_details(reading, spawn, observed_model);
        if !details.is_empty() {
            full.push(details);
        }
        let background = self.background_state(step);
        let run = reading.outcome.run.as_ref();
        // A launch refused before its agent did anything, such as one past
        // the provider's limit of agents at once: there is no agent to open,
        // and the row's detail shows why in its tool call. The CLI names the
        // agent it started; a native agent that started has a transcript.
        // One the person denied never ran, whether or not it is listed.
        let unstarted = match status {
            _ if reading.cli => {
                matches!(status, ToolStatus::Failed | ToolStatus::Denied) && run.is_none()
            }
            ToolStatus::Failed => listed.is_some_and(|agent| agent.items.is_empty()),
            ToolStatus::Denied => listed.is_none_or(|agent| agent.items.is_empty()),
            _ => false,
        };
        // The agent's glyph leads whatever its state, which the trailing
        // mark tells, once.
        let glyph = Icon::Agent;
        // Use the observed task state while a native launch tool is still
        // settling, but keep an explicit launch failure visible.
        let state = match background
            .filter(|_| matches!(status, ToolStatus::Running | ToolStatus::Succeeded))
        {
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
                // The verb says it: the agent never started.
                ToolStatus::Failed if unstarted => RowStatus {
                    detail: Some(failure(reading, output).to_owned()).filter(|why| !why.is_empty()),
                    ..RowStatus::error("")
                },
                ToolStatus::Failed => RowStatus {
                    detail: Some(failure(reading, output).to_owned()).filter(|why| !why.is_empty()),
                    ..RowStatus::error("Failed").quiet()
                },
                // Completing the launch command does not complete the
                // separate session: say how it stands, or only that it
                // was accepted.
                _ if reading.cli && !spawn.waits => match run {
                    Some(run) => run_status(run),
                    None => RowStatus::plain("Launch accepted", disclosure::Mark::Pending),
                },
                _ => run.map_or_else(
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
                _ if !unstarted => "Started",
                ToolStatus::Denied => "Didn't start",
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
        let owner = self.row_target(item);
        let line = disclosure::row_named(
            row.headline(),
            name,
            row.glyph,
            (row.state.tone == Tone::Error).then_some(ToolStatus::Failed.into()),
            trailing,
            Some(expanded),
            Some(self.step_toggle(item, row.place)),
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
        let told = row.state.told();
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
                widget::button::link(format!(
                    "Open {}",
                    Self::short_description(&row.label, OPEN_LABEL_CHARS)
                ))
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

    /// How the agents a step left running in the background are doing now,
    /// for as long as this conversation tracks them.
    fn background_state(&self, step: &Step) -> Option<BackgroundState<'_>> {
        let Kind::Spawn(spawn) = &step.reading.kind else {
            return None;
        };
        if spawn.waits || step.reading.cli {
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
                        transcript_surface,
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
                        transcript_surface,
                    )),
                    None => rows.push(
                        design::caption(if item.content.status() == Some(ToolStatus::Running) {
                            "The plan waits for your answer at the end of the conversation."
                        } else {
                            "The plan wasn't kept with this conversation."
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
        if let Some(run) = &step.reading.outcome.run
            && !run.result.is_empty()
            && let Some(result) = step.answers.last()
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

    /// What the agent `item` started reported when it ended, which came
    /// back as a message of its own and folds into the launch's detail,
    /// where `step` gave no result of its own.
    fn folded_report_block(
        &self,
        item: &chat::Item,
        step: &Step,
        settings: markdown::Settings,
    ) -> Option<Element<'static, Message>> {
        if step
            .reading
            .outcome
            .run
            .as_ref()
            .is_some_and(|run| !run.result.is_empty())
        {
            return None;
        }
        if let Some((report, reported)) = self.folded_report(item)
            && let ItemContent::Delivery {
                kind: chat::DeliveryKind::Report,
                body,
                ..
            } = &report.content
            && !body.trim().is_empty()
        {
            // What a background agent reported when it ended, which came
            // back as a message of its own; an agent that ended with nothing
            // to report says how it ended on its row.
            // Its body is parsed once the row first opens on it.
            let body = if reported.document.is_none() && !reported.placeholder {
                design::caption("Loading report…").into()
            } else {
                prose::view(reported, settings, self.target, self.find.as_deref())
            };
            return Some(self.captioned_block(
                "Result".to_owned(),
                self.folded(item, REPORT_PART, body, "Show more", design::sunken),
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
                transcript_surface,
            ),
            (Text::File(path), _) => design::caption(format!("The contents of {path}")).into(),
            _ => design::caption("Read from standard input, which the transcript does not show")
                .into(),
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
        let body =
            prose::content_view(cached, content, settings, self.target, self.find.as_deref());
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
mod identity_tests {
    use super::*;

    /// A type someone chose follows the agent's name after the row's
    /// separator, so it does not read as part of the name; the default type
    /// is left off, and a type that is the agent's only name is not repeated.
    #[test]
    fn an_agent_row_sets_a_chosen_type_apart_from_its_name() {
        let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
        let row = |runtime: &mut Runtime, input: serde_json::Value, status: ToolStatus| {
            let step = claude_step("Agent", input, "");
            let Kind::Spawn(spawn) = step.step().reading.kind.clone() else {
                panic!("an Agent call starts an agent");
            };
            std::sync::Arc::make_mut(&mut runtime.snapshot)
                .subagents
                .clear();
            runtime.spawn_row(step.step(), &spawn, status, "")
        };
        let chosen = row(
            &mut runtime,
            serde_json::json!({"description": "Find callers", "prompt": "Find them.", "subagent_type": "**Explore**"}),
            ToolStatus::Running,
        );
        assert_eq!(
            (chosen.verb.as_ref(), chosen.shown.as_str()),
            ("Started", "Find callers")
        );
        assert_eq!(chosen.preview, "");
        let kind = chosen.agent_type.as_ref().unwrap();
        assert_eq!(kind.drawn().as_deref(), Some("· Explore"));
        assert!(chosen.described().1.ends_with(" · Explore"));

        // Refused, the row reads "Couldn't start Review the change", with
        // nothing run on after the name.
        for (status, verb) in [
            (ToolStatus::Running, "Started"),
            (ToolStatus::Failed, "Couldn't start"),
        ] {
            let step = claude_step(
                "Agent",
                serde_json::json!({"description": "Review the change", "prompt": "Review it.", "subagent_type": "general-purpose"}),
                "",
            );
            let Kind::Spawn(spawn) = step.step().reading.kind.clone() else {
                panic!("an Agent call starts an agent");
            };
            std::sync::Arc::make_mut(&mut runtime.snapshot).subagents = vec![chat::Subagent {
                id: "toolu_step".into(),
                kind: String::new(),
                description: "Review the change".into(),
                status,
                model: None,
                waiting: false,
                detail: String::new(),
                background: true,
                items: Vec::new(),
            }];
            let default = runtime.spawn_row(step.step(), &spawn, status, "");
            assert_eq!(
                (default.verb.as_ref(), default.shown.as_str()),
                (verb, "Review the change")
            );
            assert_eq!(default.preview, "");
            assert_eq!(default.agent_type.as_ref().unwrap().drawn(), None);
            let (tip, name) = default.described();
            let tip = tip.plain();
            assert!(tip.contains("general-purpose"), "{tip}");
            assert!(name.contains("general-purpose"), "{name}");
        }

        let unnamed = row(
            &mut runtime,
            serde_json::json!({"prompt": "", "subagent_type": "Explore"}),
            ToolStatus::Running,
        );
        assert_eq!(unnamed.label, "Explore");
        assert_eq!(unnamed.agent_type, None);
    }

    #[test]
    fn cli_spawn_preview_names_the_destination_without_repeating_the_task() {
        let (runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
        let name = "cross-project-reviewer-with-a-distinctive-name";
        // Longer than the task preview, within the channel title's limit.
        let long_task = "Review the deployment carefully. ".repeat(7);
        let long_destination = format!("in channel “{}”", long_task.trim());
        let oversized_task = "x".repeat(TIP_CHARS + 100);
        // A task is previewed as a conversation title would be.
        let oversized_preview = format!("in channel “Release” · {}…", "x".repeat(79));
        for (name, placed, title, task, expected) in [
            (
                name,
                true,
                Some("Release"),
                "Review deployment",
                "in channel “Release” · Review deployment",
            ),
            (
                name,
                true,
                Some("Review the cards"),
                "Review the cards",
                "in channel “Review the cards”",
            ),
            (
                name,
                true,
                Some("Review the cards"),
                "Review  the cards",
                "in channel “Review the cards”",
            ),
            (
                name,
                true,
                Some("Review the cards"),
                "\n Review the cards \nKeep the details",
                "in channel “Review the cards”",
            ),
            (name, true, Some("Release"), "", "in channel “Release”"),
            (
                name,
                true,
                None,
                "Review deployment",
                "in another channel · Review deployment",
            ),
            (name, false, None, "Review deployment", "Review deployment"),
            (
                name,
                true,
                Some(long_task.trim()),
                long_task.as_str(),
                long_destination.as_str(),
            ),
            (
                name,
                true,
                Some("Release"),
                oversized_task.as_str(),
                oversized_preview.as_str(),
            ),
            // An agent started without a name goes by its task, so a
            // channel titled for that task is only another channel.
            (
                "",
                true,
                Some("Review the cards"),
                "Review the cards\nKeep the details",
                "in another channel",
            ),
            (
                "",
                true,
                Some("Release"),
                "Review deployment",
                "in channel “Release”",
            ),
            ("", true, None, "Review deployment", "in another channel"),
            // A long task is cut as the name, so the destination still shows.
            (
                "",
                true,
                Some("Release"),
                long_task.as_str(),
                "in channel “Release”",
            ),
            ("", false, None, "Review deployment", ""),
        ] {
            let spawn = Spawn {
                agents: vec![crate::chat::coordination::Delegate {
                    name: name.into(),
                    kind: String::new(),
                    description: String::new(),
                    prompt: Text::Inline(task.into()),
                }],
                ..Default::default()
            };
            let reading = Coordinated::new(Coordination {
                kind: Kind::Spawn(spawn.clone()),
                outcome: crate::chat::coordination::Outcome {
                    run: Some(Run {
                        agent: "1a2b3c4d".into(),
                        placed_in: placed.then(|| crate::control::PlacedIn {
                            channel: crate::model::ChannelId::new(),
                            title: title.map(str::to_owned),
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                subagents: Vec::new(),
                cli: true,
                sequence: None,
            });
            let row = runtime.spawn_row(reading.step(), &spawn, ToolStatus::Succeeded, "");
            assert_eq!(row.verb, "Started");
            if name.is_empty() {
                let task = crate::agent_execution::task_line(task).unwrap();
                assert_eq!(row.shown, Runtime::short_description(&task, LABEL_CHARS));
            } else {
                assert_eq!(row.shown, name, "the name stays whole in either layout");
            }
            assert_eq!(row.preview, expected);
            assert_eq!(row.state.text, "Launch accepted");
            let (tip, accessible) = row.described();
            let tip = tip.plain();
            assert!(accessible.contains(expected));
            if placed {
                let destination = expected.split(" · ").next().unwrap();
                assert!(tip.contains(destination), "{tip}");
            }
        }
    }

    fn running_command(id: &str, command: &str) -> chat::Item {
        chat::Item {
            id: id.into(),
            role: chat::Role::Assistant,
            content: ItemContent::Command {
                label: "Run the check".into(),
                command: command.into(),
                working_directory: String::new(),
                action: chat::CommandAction::Run,
                status: ToolStatus::Running,
                exit_code: None,
                duration_ms: None,
                output: String::new(),
            },
            started_at: None,
            at: None,
        }
    }

    /// A background agent's row says what it waits on in the words its tab
    /// uses, and leaves off the type it was started as by default.
    #[test]
    fn a_waiting_agents_row_names_what_it_waits_on_and_leaves_off_the_default_type() {
        let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
        let reading = claude_step(
            "Agent",
            serde_json::json!({
                "description": "Review restart safety",
                "subagent_type": "general-purpose",
                "prompt": "Review restart safety.",
                "run_in_background": true
            }),
            "Async agent launched successfully.",
        );
        let Kind::Spawn(spawn) = reading.step().reading.kind.clone() else {
            panic!("an Agent call starts an agent");
        };
        std::sync::Arc::make_mut(&mut runtime.snapshot).subagents = vec![chat::Subagent {
            id: "toolu_step".into(),
            kind: String::new(),
            description: "Review restart safety".into(),
            status: ToolStatus::Waiting,
            model: None,
            waiting: false,
            detail: String::new(),
            background: true,
            items: vec![running_command("check", "scripts/restart-check\n--verbose").into()],
        }];
        // Each change arrives as a publication, which names what each agent
        // waits on once; drawing only looks it up.
        let observe = |runtime: &mut Runtime| {
            let mut snapshot = (*runtime.snapshot).clone();
            snapshot.generation += 1;
            runtime.install_snapshot(std::sync::Arc::new(snapshot), None);
        };
        observe(&mut runtime);
        let row = |runtime: &Runtime| {
            runtime.spawn_row(reading.step(), &spawn, ToolStatus::Succeeded, "")
        };
        let started = row(&runtime);
        assert_eq!(started.shown, "Review restart safety");
        // Claude Code's default type says nothing on the row, but the
        // tooltip and the accessible name still give it.
        assert_eq!(started.preview, "");
        let kind = started.agent_type.as_ref().expect("the agent has a type");
        assert_eq!(kind.name, "general-purpose");
        assert_eq!(kind.drawn(), None);
        let (tip, name) = started.described();
        let tip = tip.plain();
        assert!(tip.contains("general-purpose"), "{tip}");
        assert!(name.ends_with(" · general-purpose"), "{name}");
        assert_eq!(started.state.text, "Waiting on scripts/restart-check");
        let agent = &runtime.snapshot.subagents[0];
        assert_eq!(
            runtime.native_child_status(agent),
            started.state.text,
            "the row and the agent's tab say the same"
        );
        // The same publication installed again is not scanned again, though
        // what is shown of it is its prose joined, not the publication.
        let mut again = (*runtime.snapshot).clone();
        again.generation += 1;
        let message = "joined ".repeat(chat::TRANSCRIPT_PART_BYTES / 3);
        let cut = super::super::logical_prose::parts("answer", &message, 0..usize::MAX);
        assert!(cut.len() > 1, "the message is held in parts");
        let source = chat::TextCopySource {
            cache: uuid::Uuid::from_u128(7),
            scope: chat::TextCopyScope::Conversation,
            token: 3,
            revision: 1,
            bytes: message.len() as u64,
        };
        again.text_copy_sources.conversation = vec![Some(source); cut.len()];
        again.items = cut;
        let again = std::sync::Arc::new(again);
        runtime.install_snapshot(again.clone(), None);
        assert!(
            !std::sync::Arc::ptr_eq(&runtime.snapshot, &again),
            "the shown publication is the joined one"
        );
        runtime.agent_work = Default::default();
        runtime.install_snapshot(again, None);
        assert_eq!(runtime.agent_work.get("toolu_step"), None);
        // Several commands are counted, and work it never showed is unnamed.
        std::sync::Arc::make_mut(&mut runtime.snapshot).subagents[0]
            .items
            .push(running_command("soak", "scripts/soak").into());
        observe(&mut runtime);
        assert_eq!(row(&runtime).state.text, "Waiting on 2 commands");
        // Drawn muted after the agent's name, beside the mark of waiting on
        // its own work, reading on from the name.
        assert_eq!(
            row(&runtime).state.trailing(None),
            disclosure::Trailing {
                detail: Some("waiting on 2 commands".into()),
                mark: Some(disclosure::Mark::WaitingOnBackgroundWork),
                elapsed: None,
            }
        );
        // A long command is cut once, where the tab cuts it, and the row's
        // bound leaves that cut whole.
        std::sync::Arc::make_mut(&mut runtime.snapshot).subagents[0].items =
            vec![running_command("long", "scripts/restart-check-every-release-path").into()];
        observe(&mut runtime);
        let long = row(&runtime).state.text;
        assert_eq!(long, "Waiting on scripts/restart-check-ev…");
        assert_eq!(long.chars().count(), disclosure::STATUS_CHARS);
        std::sync::Arc::make_mut(&mut runtime.snapshot).subagents[0]
            .items
            .clear();
        observe(&mut runtime);
        assert_eq!(row(&runtime).state.text, "Waiting on background work");
        // Work it does not name is told by the mark alone.
        assert_eq!(row(&runtime).state.trailing(None).detail, None);
        // Known only from a listing, it is neither working nor finished.
        for (status, detail) in [
            (ToolStatus::Running, chat::UNLOADED_CHILD_RUNNING),
            (ToolStatus::Succeeded, chat::UNLOADED_CHILD),
        ] {
            let agent = &mut std::sync::Arc::make_mut(&mut runtime.snapshot).subagents[0];
            agent.status = status;
            agent.detail = detail.into();
            observe(&mut runtime);
            assert_eq!(row(&runtime).state.text, detail);
            assert_eq!(
                row(&runtime).state.trailing(None).mark,
                Some(disclosure::Mark::NotLoaded)
            );
        }
        std::sync::Arc::make_mut(&mut runtime.snapshot).subagents[0]
            .detail
            .clear();
        // Settled, it names no work.
        std::sync::Arc::make_mut(&mut runtime.snapshot).subagents[0].status = ToolStatus::Succeeded;
        observe(&mut runtime);
        assert_eq!(row(&runtime).state.text, "Finished");
        assert_eq!(
            row(&runtime).state.trailing(Some("4m 2s".into())),
            disclosure::Trailing {
                detail: None,
                mark: Some(disclosure::Mark::Finished),
                elapsed: Some("4m 2s".into()),
            }
        );
    }

    /// A row for several agents names what one waits on only when it is the
    /// one waiting; the work of several is theirs to say on their own tabs.
    #[test]
    fn a_row_for_several_agents_names_work_only_when_one_waits() {
        let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
        let agent = |id: &str, status: ToolStatus, command: &str| chat::Subagent {
            id: id.into(),
            kind: id.into(),
            description: String::new(),
            status,
            model: None,
            waiting: false,
            detail: String::new(),
            background: true,
            items: vec![running_command(&format!("{id}-check"), command).into()],
        };
        let delegate = |name: &str| crate::chat::coordination::Delegate {
            name: name.into(),
            kind: String::new(),
            description: String::new(),
            prompt: Text::Inline(String::new()),
        };
        let reading = Coordinated::new(Coordination {
            kind: Kind::Spawn(Spawn {
                agents: vec![delegate("docs"), delegate("tests")],
                ..Default::default()
            }),
            outcome: Default::default(),
            subagents: vec!["docs".into(), "tests".into()],
            cli: false,
            sequence: None,
        });
        let mut state = |docs: ToolStatus, tests: ToolStatus| {
            std::sync::Arc::make_mut(&mut runtime.snapshot).subagents = vec![
                agent("docs", docs, "scripts/build-docs"),
                agent("tests", tests, "scripts/test"),
            ];
            runtime.agent_work.observe(&runtime.snapshot.subagents);
            runtime
                .background_state(reading.step())
                .map(|state| state.caption().into_owned())
        };
        assert_eq!(
            state(ToolStatus::Waiting, ToolStatus::Succeeded).as_deref(),
            Some("Waiting on scripts/build-docs")
        );
        assert_eq!(
            state(ToolStatus::Waiting, ToolStatus::Waiting).as_deref(),
            Some("Waiting on background work")
        );
        // A refused agent reads as its tab says, not as a stopped one.
        assert_eq!(
            state(ToolStatus::Denied, ToolStatus::Succeeded).as_deref(),
            Some("Denied")
        );
        assert_eq!(
            state(ToolStatus::Denied, ToolStatus::Stopped).as_deref(),
            Some("Stopped")
        );
    }

    fn claude_step(name: &str, input: serde_json::Value, output: &str) -> Coordinated {
        let item = chat::Item {
            id: "toolu_step".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Tool {
                name: name.into(),
                input: input.to_string(),
                output: output.into(),
                status: ToolStatus::Succeeded,
            },
            started_at: None,
            at: None,
        };
        Coordinated::of(chat::coordination::recognize(&item, Provider::Claude))
    }

    /// An answered plan is one row named by its title, saying how it was
    /// answered, which opens to the plan and what was asked to change rather
    /// than the call: keeping it planning is no failure.
    #[test]
    fn an_answered_plan_reads_as_its_title_and_answer() {
        let plan = "# Retry failed uploads\n\nThe worker gives up after one error.\n\n1. Retry";
        let row = |output: &str, status: ToolStatus| {
            let step = claude_step("ExitPlanMode", serde_json::json!({ "plan": plan }), output);
            let Kind::Plan(reading) = &step.step().reading.kind else {
                panic!("{:?}", step.step().reading.kind);
            };
            assert!(step.is_card() && !step.step().reading.involves_agents());
            assert_eq!(step.glyph(), Some(Icon::List));
            assert_eq!(step.summary(), "Proposed a plan");
            assert_eq!(step.copy_text().as_deref(), Some(plan));
            Runtime::plan_row(step.step(), reading, status, output)
        };
        let approved = row("Approved · auto-accept edits", ToolStatus::Succeeded);
        assert_eq!(
            (
                approved.verb.as_ref(),
                approved.label.as_str(),
                approved.preview.as_str()
            ),
            ("Proposed a plan", "Retry failed uploads", "")
        );
        assert!(
            approved
                .full
                .starts_with("The worker gives up after one error."),
            "the tooltip gives what it says: {}",
            approved.full
        );
        assert_eq!(approved.state.text, "Approved, auto-accept edits");
        assert_eq!(approved.state.tone, Tone::Plain);
        assert!(approved.open.is_none(), "pressing it shows the plan");
        assert_eq!(approved.copy, "Copy plan");

        let kept = row("Kept planning\n\nSmaller steps", ToolStatus::Succeeded);
        assert_eq!(kept.state.text, "Kept planning");
        assert_eq!(kept.state.tone, Tone::Plain, "no failure");
        assert_eq!(kept.preview, "Smaller steps", "what was asked to change");

        let waiting = row("", ToolStatus::Running);
        assert_eq!(waiting.state.text, "Waiting for you to review a plan");
        assert_eq!(
            row("[Request interrupted by user]", ToolStatus::Stopped)
                .state
                .text,
            "Not answered"
        );
        let failed = row("You are not in plan mode.", ToolStatus::Failed);
        assert_eq!(failed.state.tone, Tone::Error);
        assert_eq!(
            failed.state.detail.as_deref(),
            Some("You are not in plan mode.")
        );
        // Refused by the person: their answer, said plainly, not a failure.
        let denied = row("The user doesn't want to proceed.", ToolStatus::Denied);
        assert_eq!(
            (denied.state.text.as_ref(), denied.state.tone),
            ("Denied", Tone::Plain)
        );
        assert_eq!(denied.state.mark, Some(disclosure::Mark::Denied));

        // The plan and what was asked are prepared to draw, folded.
        let step = claude_step(
            "ExitPlanMode",
            serde_json::json!({ "plan": plan }),
            "Kept planning\n\nSmaller steps",
        );
        assert_eq!(step.contents().count(), 2);
    }

    /// An agent Claude refused to start, past its limit of agents at once,
    /// says so where it was asked for, and pressing it shows why; one that
    /// worked before it failed is still an agent to open.
    #[test]
    fn a_refused_launch_reads_as_one_that_never_started() {
        let refusal =
            "Concurrent subagent limit reached. You can run 20 subagents at once. Do not retry.";
        let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
        let step = claude_step(
            "Agent",
            serde_json::json!({"description": "Review the change", "prompt": "Review the change on this branch.", "subagent_type": "general-purpose"}),
            refusal,
        );
        let Kind::Spawn(spawn) = &step.step().reading.kind else {
            panic!("an Agent call starts an agent");
        };
        for worked in [false, true] {
            let items = if worked {
                vec![std::sync::Arc::new(chat::Item {
                    id: "child".into(),
                    role: chat::Role::Assistant,
                    content: ItemContent::Text {
                        text: "Reading the diff.".into(),
                        thinking: false,
                        phase: chat::Phase::Final,
                    },
                    started_at: None,
                    at: None,
                })]
            } else {
                Vec::new()
            };
            std::sync::Arc::make_mut(&mut runtime.snapshot).subagents = vec![chat::Subagent {
                id: "toolu_step".into(),
                kind: "general-purpose".into(),
                description: "Review the change".into(),
                status: ToolStatus::Failed,
                model: None,
                waiting: false,
                detail: refusal.into(),
                background: false,
                items,
            }];
            let row = runtime.spawn_row(step.step(), spawn, ToolStatus::Failed, refusal);
            let (tip, accessible) = row.described();
            let tip = tip.plain();
            assert!(tip.contains(refusal), "{worked}: {tip}");
            assert!(accessible.contains(refusal), "{worked}: {accessible}");
            if worked {
                assert_eq!(row.verb, "Started");
                assert_eq!(row.state.text, "Failed");
                // Its failure is marked once, by the row's leading glyph.
                assert_eq!(row.state.trailing(None), disclosure::Trailing::default());
                // The tooltip names the agent whole, then how it stands.
                assert!(
                    tip.starts_with(&format!("Started {}\nFailed: {refusal}", row.label)),
                    "{tip}"
                );
                assert!(row.open.is_some(), "its transcript opens");
            } else {
                assert_eq!(row.verb, "Couldn't start");
                assert_eq!(row.state.text, "", "the verb says it failed");
                assert!(row.open.is_none(), "there is no agent to open");
                assert!(accessible.starts_with("Couldn't start "), "{accessible}");
                assert_eq!(tip.matches(refusal).count(), 1, "the reason once: {tip}");
                // A state with no words gives its bare reason, not ": reason",
                // after what could not start.
                assert!(
                    tip.starts_with(&format!("Couldn't start {}\n{refusal}", row.label)),
                    "{tip}"
                );
            }
        }
    }

    /// #3818: an agent the person refused to start is their settled answer.
    /// Its row says "Denied" in plain words with the mark its tab carries,
    /// never "Failed" in the error tone, whether or not its provider listed
    /// it.
    #[test]
    fn a_denied_launch_reads_as_the_persons_answer_not_a_failure() {
        let reason = "The user doesn't want to proceed with this tool use.";
        let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
        let step = claude_step(
            "Agent",
            serde_json::json!({"description": "Review the change", "prompt": "Review the change on this branch.", "subagent_type": "general-purpose"}),
            reason,
        );
        let Kind::Spawn(spawn) = &step.step().reading.kind else {
            panic!("an Agent call starts an agent");
        };
        let denied_child = || chat::Subagent {
            id: "toolu_step".into(),
            kind: "general-purpose".into(),
            description: "Review the change".into(),
            status: ToolStatus::Denied,
            model: None,
            waiting: false,
            detail: reason.into(),
            background: false,
            items: Vec::new(),
        };
        for listed in [false, true] {
            std::sync::Arc::make_mut(&mut runtime.snapshot).subagents = if listed {
                vec![denied_child()]
            } else {
                Vec::new()
            };
            let row = runtime.spawn_row(step.step(), spawn, ToolStatus::Denied, reason);
            assert_eq!(row.verb, "Didn't start", "listed: {listed}");
            assert_eq!(row.state.text, "Denied");
            assert_eq!(row.state.tone, Tone::Plain, "no error tone");
            assert_eq!(row.state.mark, Some(disclosure::Mark::Denied));
            assert_eq!(
                row.state.trailing(None).detail.as_deref(),
                Some("denied"),
                "the row says it in words beside its mark"
            );
            assert!(row.open.is_none(), "there is no agent to open");
            let (tip, accessible) = row.described();
            let tip = tip.plain();
            assert!(!tip.contains("Failed") && !accessible.contains("Failed"));
            // A plain state's tooltip gives the person's answer as it came.
            assert!(
                tip.starts_with(&format!("Didn't start {}\n{reason}", row.label)),
                "{tip}"
            );
        }
    }

    /// However long an agent's name or a step's text, its row stays one line
    /// in a narrow pane, as tall as a row with short ones. The row's
    /// accessible name keeps the agent whole, and drawing the row leaves the
    /// transcript item as it was.
    #[test]
    fn a_narrow_row_stays_one_line_and_names_its_agent_whole() {
        use iced::advanced::{Layout, layout, widget::Tree};
        use iced_accessibility::accesskit::Role;

        let rows = |name: &str, task: &str, message: &str| {
            let items = [
                (
                    "spawn",
                    "Agent",
                    serde_json::json!({
                        "subagent_type": name,
                        "description": task,
                        "prompt": message
                    }),
                ),
                (
                    "message",
                    "SendMessage",
                    serde_json::json!({
                        "to": "spawn",
                        "message": message,
                        "summary": "Review request"
                    }),
                ),
            ]
            .map(|(id, tool, input)| chat::Item {
                id: id.into(),
                role: chat::Role::Assistant,
                content: ItemContent::Tool {
                    name: tool.into(),
                    input: input.to_string(),
                    output: String::new(),
                    status: ToolStatus::Succeeded,
                },
                started_at: None,
                at: None,
            });
            let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&items);
            Arc::make_mut(&mut runtime.snapshot)
                .subagents
                .push(chat::Subagent {
                    id: "spawn".into(),
                    kind: name.into(),
                    description: task.into(),
                    status: ToolStatus::Succeeded,
                    model: None,
                    waiting: false,
                    detail: String::new(),
                    background: false,
                    items: Vec::new(),
                });
            let renderer = crate::app::tests::headless_renderer();
            items
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    let cached = &runtime.cache[&item.id];
                    let coordinated = cached.coordination.as_deref().unwrap();
                    let settings =
                        design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
                    let mut element =
                        runtime.coordination_card(item, cached, coordinated, settings);
                    let mut tree = Tree::new(element.as_widget());
                    let node = element.as_widget_mut().layout(
                        &mut tree,
                        &renderer,
                        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(200.0, 800.0)),
                    );
                    let accessible = element.as_widget().a11y_nodes(
                        Layout::new(&node),
                        &tree,
                        iced::mouse::Cursor::Unavailable,
                    );
                    let named = accessible
                        .root()
                        .iter()
                        .chain(accessible.children())
                        .filter(|node| node.node().role() == Role::Button)
                        .filter_map(|node| node.node().label().map(str::to_owned))
                        .collect::<Vec<_>>();
                    assert_eq!(runtime.snapshot.items[index].as_ref(), item);
                    (node.size(), named)
                })
                .collect::<Vec<_>>()
        };
        let name = format!("Reviewer {}", "界".repeat(300));
        let task = format!("Verify {}\nRetain the full task", "permissions ".repeat(80));
        let long = rows(&name, &task, &"Review the fixture ".repeat(200));
        let short = rows("Reviewer", "Verify", "Review the fixture");
        for ((long_size, named), (short_size, _)) in long.iter().zip(&short) {
            assert_eq!(long_size.width, 200.0);
            assert_eq!(
                long_size.height, short_size.height,
                "a long name or text must not wrap the row"
            );
            assert!(
                matches!(named.as_slice(), [label] if label.contains(&name)),
                "the row is one control named with its agent whole: {named:?}"
            );
        }
    }

    /// A row says what its step did as every step's row does, in one run
    /// of the row's words: the verb and whom, any agent type, then what was
    /// said after a colon, or what else it did after the row's separator.
    /// What the row's state gives way to is the verb, the name and the
    /// number that tells two agents of one name apart, never what follows
    /// them, and a long name only as far as a recipient's would be kept.
    #[test]
    fn a_rows_words_are_one_line_whose_start_its_state_gives_way_to() {
        let row = |shown: &str, tag: &str, preview: &str, quoted: bool| Row {
            place: None,
            glyph: Icon::Agent,
            verb: "Started".into(),
            label: shown.to_owned(),
            shown: shown.to_owned(),
            tag: tag.to_owned(),
            preview: preview.to_owned(),
            quoted,
            agent_type: None,
            full: String::new(),
            state: RowStatus::plain("Queued", disclosure::Mark::Pending),
            elapsed: None,
            open: None,
            several: false,
            copy: "Copy prompt",
        };
        let line = |row: &Row| match row.headline() {
            disclosure::Headline::Line { text, kept } => (text, kept),
            _ => panic!("a row is one line"),
        };
        let typed = Row {
            agent_type: Some(AgentType::of(Provider::Claude, "Explore")),
            ..row("Review restart safety", " 2", "", false)
        };
        assert_eq!(
            line(&typed),
            (
                "Started Review restart safety 2 · Explore".to_owned(),
                "Started Review restart safety 2".to_owned()
            )
        );
        // Claude's default type tells the reader nothing, so is left off.
        let default = Row {
            agent_type: Some(AgentType::of(Provider::Claude, AgentType::CLAUDE_DEFAULT)),
            ..row("Review restart safety", "", "", false)
        };
        assert_eq!(line(&default).0, "Started Review restart safety");
        // What was said follows a colon; anything else the separator.
        let said = Row {
            verb: "Message to".into(),
            ..row("reviewer", "", "The repo moved", true)
        };
        assert_eq!(line(&said).0, "Message to reviewer: The repo moved");
        assert_eq!(
            line(&row("Docs", "", "in another channel", false)).0,
            "Started Docs · in another channel"
        );
        // A long name is kept only as far as a recipient's would be.
        let long = "Confirm every supported upgrade path still migrates from the oldest release";
        assert_eq!(
            line(&row(long, "", "", false)).1,
            format!("Started {}", Runtime::short_description(long, LABEL_CHARS))
        );
        // A row with no name, as a plan with no title, is its verb and text.
        let untitled = Row {
            verb: PLAN_VERB.into(),
            ..row("", "", "Move the parser", false)
        };
        assert_eq!(
            line(&untitled),
            (
                format!("{PLAN_VERB} · Move the parser"),
                PLAN_VERB.to_owned()
            )
        );
    }

    /// A row's detail opens with how its step went, in one sentence: the
    /// reason goes on from the state's words, or follows them.
    #[test]
    fn a_rows_detail_tells_how_it_went_in_a_sentence() {
        let queued = RowStatus {
            detail: Some("Queued for its next step".into()),
            ..RowStatus::plain("Queued", disclosure::Mark::Pending)
        };
        assert_eq!(queued.told(), "Queued for its next step");
        let refused = RowStatus {
            detail: Some("No agent named 'docs' is reachable.".into()),
            ..RowStatus::error("Not sent")
        };
        assert_eq!(
            refused.told(),
            "Not sent: No agent named 'docs' is reachable."
        );
        let unstarted = RowStatus {
            detail: Some("Too many agents.".into()),
            ..RowStatus::error("")
        };
        assert_eq!(unstarted.told(), "Too many agents.");
        assert_eq!(
            RowStatus::plain("Delivered", disclosure::Mark::Finished).told(),
            "Delivered"
        );
    }

    /// A delivered message says so as a finished step does, by its mark
    /// beside the time alone; one still waiting for its recipient keeps its
    /// word there, in the same muted caption, beside a clock that stays
    /// where a narrow row's words give way.
    #[test]
    fn a_delivered_message_is_marked_as_a_finished_step_and_a_queued_one_says_so() {
        let delivered = received(Arrival::Started).trailing(None);
        assert_eq!(delivered.detail, None);
        assert_eq!(delivered.mark, Some(disclosure::Mark::Finished));
        let queued = received(Arrival::WhenIdle).trailing(None);
        assert_eq!(queued.detail.as_deref(), Some("queued"));
        assert_eq!(queued.mark, Some(disclosure::Mark::Pending));
    }

    /// #8210: every state a row tells in words also has a mark, or is a
    /// failure, which the row's leading glyph marks. A narrow row keeps only
    /// the mark, so a state without one would leave its slot empty, as a
    /// queued message's did.
    #[test]
    fn every_state_a_row_words_keeps_a_mark_where_the_words_give_way() {
        let arrivals = [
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
        ];
        let states = [
            State::Accepted,
            State::Running,
            State::Waiting,
            State::Succeeded,
            State::Failed,
            State::Cancelled,
            State::Interrupted,
        ];
        let background = [
            BackgroundState::Working,
            BackgroundState::Waiting,
            BackgroundState::OnBackgroundWork(None),
            BackgroundState::OnBackgroundWork(Some("Waiting on cargo test")),
            BackgroundState::Failed,
            BackgroundState::Stopped,
            BackgroundState::Denied,
            BackgroundState::Ended,
            BackgroundState::Finished,
            BackgroundState::Unloaded(crate::chat::UNLOADED_CHILD),
        ];
        let run = |state| Run {
            state: Some(state),
            ..Run::default()
        };
        let told: Vec<RowStatus> = arrivals
            .into_iter()
            .map(received)
            .chain(states.into_iter().map(|state| run_status(&run(state))))
            .chain([run_status(&Run::default())])
            .chain(background.into_iter().map(BackgroundState::status))
            .collect();
        for state in told {
            let trailing = state.trailing(None);
            assert!(
                trailing.mark.is_some() || state.tone == Tone::Error,
                "{:?} leaves a narrow row's slot empty",
                state.text
            );
        }
    }

    /// #8210: "resumed" and "answered" say more than that a message went -
    /// it woke an agent that had stopped, or it has an answer to read - so
    /// their words stay beside the finish mark, where "delivered" is told
    /// by the mark alone.
    #[test]
    fn a_message_that_resumed_an_agent_or_was_answered_says_so_beside_its_finish() {
        let resumed = claude_step(
            "SendMessage",
            serde_json::json!({"to": "a77f00d1e2b3c4d5a", "message": "Resume the audit."}),
            r#"{"success":true,"message":"Resuming agent a77f00d","resumedAgentId":"a77f00d1e2b3c4d5a"}"#,
        );
        let step = resumed.step();
        let Kind::Message(message) = &step.reading.kind else {
            panic!("a message");
        };
        let state = message_state(&step.reading, message, ToolStatus::Succeeded, "");
        let trailing = state.trailing(None);
        assert_eq!(trailing.detail.as_deref(), Some("resumed"));
        assert_eq!(trailing.mark, Some(disclosure::Mark::Finished));

        let mut item = running_command("asked", "cagents ask peer 'ok?'");
        if let ItemContent::Command {
            status,
            exit_code,
            output,
            ..
        } = &mut item.content
        {
            *status = ToolStatus::Succeeded;
            *exit_code = Some(0);
            *output = "ab12  from session 95fcd1b9\n  Yes, it is ready.\n".into();
        }
        let asked = Coordinated::of(chat::coordination::recognize(&item, Provider::Claude));
        let step = asked.step();
        let Kind::Message(message) = &step.reading.kind else {
            panic!("a message");
        };
        let (status, output) = reported(&item, step);
        let trailing = message_state(&step.reading, message, status, output).trailing(None);
        assert_eq!(trailing.detail.as_deref(), Some("answered"));
        assert_eq!(trailing.mark, Some(disclosure::Mark::Finished));

        let delivered = received(Arrival::Prompted).trailing(None);
        assert_eq!(
            (delivered.detail, delivered.mark),
            (None, Some(disclosure::Mark::Finished))
        );
    }

    /// #8210: a folded group of messages counts how the messages that went
    /// stand, in whole counts that fit a row's state, the verb counting the
    /// one not sent and the leading glyph marking it; its accessible name
    /// still counts every one.
    #[test]
    fn a_message_groups_state_counts_what_its_verb_does_not_and_fits_its_row() {
        let queued = r#"{"success":true,"message":"Message queued for delivery to a1892b93e88999a7d at its next tool round."}"#;
        let items: Vec<chat::Item> = [
            ("a1892b93e88999a7d", queued),
            ("a1892b93e88999a7d", queued),
            (
                "release-notes",
                r#"{"success":false,"message":"No agent named 'release-notes' is reachable."}"#,
            ),
            (
                "a77f00d1e2b3c4d5a",
                r#"{"success":true,"message":"Resuming agent a77f00d","resumedAgentId":"a77f00d1e2b3c4d5a"}"#,
            ),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (to, output))| chat::Item {
            id: format!("toolu_send_{index}"),
            role: chat::Role::Assistant,
            content: ItemContent::Tool {
                name: "SendMessage".into(),
                input: serde_json::json!({"to": to, "message": "The repo moved."}).to_string(),
                output: output.into(),
                status: ToolStatus::Succeeded,
            },
            started_at: None,
            at: None,
        })
        .collect();
        let sent: Vec<Coordinated> = items
            .iter()
            .map(|item| Coordinated::of(chat::coordination::recognize(item, Provider::Claude)))
            .collect();
        let run = MessageRun::of(
            items
                .iter()
                .zip(&sent)
                .map(|(item, coordinated)| (item, coordinated.step())),
            &|_| None,
        )
        .expect("messages");
        assert_eq!((run.verb, run.count.as_str()), ("Sent", "3 of 4 messages"));
        assert_eq!(run.state.text, "2 queued · 1 resumed");
        assert_eq!(run.status, Some(disclosure::Status::PartlyFailed));
        assert_eq!(
            run.state.trailing(None).mark,
            Some(disclosure::Mark::Pending)
        );
        assert!(run.line().ends_with("· 1 not sent · 2 queued · 1 resumed"));
        // However many ways they stand, the row's state is whole counts
        // that fit it, the rest in the tooltip.
        let many = rollup(vec![
            RowStatus::warning("Not confirmed"),
            RowStatus::plain("Queued", disclosure::Mark::Pending),
            RowStatus::plain("In inbox", disclosure::Mark::Pending),
            RowStatus::plain("Handed over", disclosure::Mark::Pending),
            RowStatus::plain("Delivered", disclosure::Mark::Finished).quiet(),
        ]);
        assert!(many.text.chars().count() <= disclosure::STATUS_CHARS);
        assert_eq!(many.text, "1 not confirmed · 1 queued");
        assert_eq!(many.trailing(None).mark, Some(disclosure::Mark::Attention));
    }

    /// Claude addresses an agent by the agent ID it gave it, never by the
    /// call that started it: the card names the agent as its tab does, and
    /// one the conversation does not list without showing its ID.
    /// A command that ran several `cagents` invocations reads as each of
    /// them in order: a row each, its own status from its own lines of the
    /// output, its own words to copy, and one line that tells them all.
    #[test]
    fn a_command_of_several_invocations_draws_each_in_order() {
        let (runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
        let command = "cagents send bf9d5bc6 - <<'EOF'\nHeads-up: **build** fixed\nEOF\n\
                       cagents send 85652355 - <<'EOF'\nThought: rank by recency\nEOF\n\
                       cagents send 0badc0de - <<'EOF'\nNever sent\nEOF";
        let item = |status: ToolStatus, output: &str| {
            let mut item = running_command("multi", command);
            if let ItemContent::Command {
                status: kept,
                output: printed,
                ..
            } = &mut item.content
            {
                *kept = status;
                *printed = output.to_owned();
            }
            item
        };
        let first = "Sent 24aaf6b8 to session bf9d5bc6 \"Fix the build\"; it arrives as soon as that conversation is idle\n";
        let refused = "cagents: no session 85652355\n";
        let failed = item(ToolStatus::Failed, &format!("{first}{refused}"));
        let coordinated = Coordinated::of(chat::coordination::recognize(&failed, Provider::Claude));
        let steps = coordinated.steps();
        assert_eq!(steps.len(), 3);
        assert!(coordinated.is_card() && coordinated.is_message());
        assert_eq!(coordinated.rows(), 3);
        // Each step reads its own lines and stands as they say.
        let stood: Vec<(RowStatus, &str)> = steps
            .iter()
            .map(|step| {
                let (status, output) = reported(&failed, step);
                let Kind::Message(message) = &step.reading.kind else {
                    panic!("a message");
                };
                (
                    message_state(&step.reading, message, status, output),
                    output,
                )
            })
            .collect();
        assert_eq!(stood[0].1, first);
        assert_eq!(stood[0].0.text, "Queued");
        assert_eq!(stood[1].1, refused);
        assert_eq!(
            (stood[1].0.text.as_ref(), stood[1].0.detail.as_deref()),
            ("Not sent", Some("no session 85652355"))
        );
        // The refused session's row opens why rather than a session that
        // may not exist; the sent one's opens its session.
        let opens = |place: usize| {
            let (status, output) = reported(&failed, &steps[place]);
            let Kind::Message(message) = &steps[place].reading.kind else {
                panic!("a message");
            };
            runtime
                .message_row(&steps[place], message, status, output)
                .open
                .is_some()
        };
        assert_eq!((opens(0), opens(1)), (true, false));
        // The send the command never reached was not refused: it did not run.
        let (status, output) = reported(&failed, &steps[2]);
        let not_run = unreached(&steps[2], status, output, false).expect("not reached");
        assert_eq!(
            (
                not_run.text.as_ref(),
                not_run.tone,
                not_run.detail.as_deref()
            ),
            ("Not run", Tone::Plain, Some(NOT_REACHED)),
        );
        assert!(unreached(&steps[1], ToolStatus::Failed, refused, false).is_none());
        // How the item stands is the step that needs the reader first.
        assert_eq!(coordinated.status(ToolStatus::Failed), ToolStatus::Failed);
        // Each row copies its own words; the card's copy is all of them.
        assert_eq!(
            (0..3)
                .map(|place| coordinated.copy_step_text(place))
                .collect::<Vec<_>>(),
            [
                Some("Heads-up: **build** fixed\n".to_owned()),
                Some("Thought: rank by recency\n".to_owned()),
                Some("Never sent\n".to_owned()),
            ]
        );
        assert_eq!(
            coordinated.copy_text().as_deref(),
            Some("Heads-up: **build** fixed\n\n\nThought: rank by recency\n\n\nNever sent\n")
        );
        // Their folds are kept apart.
        assert_eq!(
            steps
                .iter()
                .map(|step| step.part("body"))
                .collect::<Vec<_>>(),
            ["0/body", "1/body", "2/body"]
        );
        assert_eq!(
            coordinated.summary(),
            "Message to Fix the build, then message to session 85652355, then message to session 0badc0de"
        );
        // The run counts only the message that went; the verb counts the
        // one refused, and the leading glyph marks it.
        let run =
            MessageRun::of(steps.iter().map(|step| (&failed, step)), &|_| None).expect("messages");
        assert_eq!((run.verb, run.count.as_str()), ("Sent", "1 of 3 messages"));
        assert_eq!(run.state.text, "1 queued · 1 not run");
        assert_eq!(run.status, Some(disclosure::Status::PartlyFailed));
        // A row each, in order, as one card.
        let sent = item(ToolStatus::Running, first);
        let coordinated = Coordinated::of(chat::coordination::recognize(&sent, Provider::Claude));
        let mut behind = false;
        let rows: Vec<String> = coordinated
            .steps()
            .iter()
            .map(|step| {
                let (status, output) = reported(&sent, step);
                let Kind::Message(message) = &step.reading.kind else {
                    panic!("a message");
                };
                let row = runtime.message_row(step, message, status, output);
                let state = unreached(step, status, output, behind).unwrap_or(row.state);
                behind |= status == ToolStatus::Running;
                format!(
                    "{} {} · {} · {:?}",
                    row.verb, row.label, state.text, row.place
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                "Message to Fix the build · Queued · Some(0)",
                "Message to session 85652355 · Sending · Some(1)",
                "Message to session 0badc0de · Pending · Some(2)",
            ],
            "while it runs, the next send is going and those after it wait"
        );
        // A send whose output went elsewhere shows nothing either way, so
        // it is not confirmed, rather than delivered or never run.
        let mut quiet = running_command(
            "quiet",
            "cagents send a1b2c3d4 hi >/dev/null 2>&1; cagents send 85652355 hi",
        );
        if let ItemContent::Command { status, output, .. } = &mut quiet.content {
            *status = ToolStatus::Succeeded;
            *output = first.replace("bf9d5bc6", "85652355");
        }
        let coordinated = Coordinated::of(chat::coordination::recognize(&quiet, Provider::Claude));
        let (status, output) = reported(&quiet, &coordinated.steps()[0]);
        let hidden = unreached(&coordinated.steps()[0], status, output, false).expect("hidden");
        assert_eq!(
            (hidden.text.as_ref(), hidden.tone, hidden.detail.as_deref()),
            ("Not confirmed", Tone::Warning, Some(HIDDEN))
        );
        let (status, output) = reported(&quiet, &coordinated.steps()[1]);
        assert!(unreached(&coordinated.steps()[1], status, output, false).is_none());
        // The same message said again is counted.
        let twice = running_command(
            "twice",
            "for s in a b; do cagents send main \"Rebased\"; done",
        );
        let twice = Coordinated::of(chat::coordination::recognize(&twice, Provider::Claude));
        assert_eq!(twice.summary(), "Message to main twice");
    }

    #[test]
    fn a_message_names_its_recipient_as_the_agent_tab_does() {
        let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
        std::sync::Arc::make_mut(&mut runtime.snapshot).subagents = vec![chat::Subagent {
            id: "toolu_relocate".into(),
            kind: "general-purpose".into(),
            description: "Relocate the repo".into(),
            status: ToolStatus::Running,
            model: None,
            waiting: false,
            detail: String::new(),
            background: true,
            items: Vec::new(),
        }];
        // As the daemon says the provider addresses it.
        runtime.agent_addresses =
            std::sync::Arc::new([("a1892b93e88999a7d".into(), "toolu_relocate".into())].into());
        let listed = |id: &str| runtime.listed_agent_name(id);
        let send = |to: &str, output: &str| {
            claude_step(
                "SendMessage",
                serde_json::json!({"to": to, "message": "The repo moved", "summary": "repo moved"}),
                output,
            )
        };
        let line = |coordinated: &Coordinated| {
            let (verb, label) = coordinated.line(&listed);
            format!("{verb} {label}")
        };
        let matched = send("a1892b93e88999a7d", "");
        assert_eq!(line(&matched), "Message to general-purpose");
        assert_eq!(
            runtime
                .listed_subagents(matched.step())
                .map(|agent| agent.id.as_str())
                .collect::<Vec<_>>(),
            ["toolu_relocate"],
            "the card links the transcript of the agent it reached"
        );
        // An agent from an earlier transcript, or one this conversation does
        // not list, is not named by its ID.
        let unmatched = send("a77f00d1e2b3c4d5a", "");
        assert_eq!(line(&unmatched), "Message to an agent");
        assert_eq!(runtime.listed_subagents(unmatched.step()).count(), 0);
        // A name is the agent's own word for it, until the result pins it.
        assert_eq!(line(&send("release-notes", "")), "Message to release-notes");
        let pinned = send(
            "relocate",
            r#"{"success":true,"message":"Message queued for delivery to relocate at its next tool round.","pin":{"id":"a1892b93e88999a7d","name":"relocate"}}"#,
        );
        assert_eq!(line(&pinned), "Message to general-purpose");
        assert_eq!(line(&send("*", "")), "Message to every teammate");
        assert_eq!(
            line(&send("uds:/run/user/1000/cc-socks/1.sock", "")),
            "Message to another session"
        );
        // A background agent's task is its agent ID; a shell's says nothing.
        let stop = |task: &str| {
            line(&claude_step(
                "TaskStop",
                serde_json::json!({"task_id": task}),
                "",
            ))
        };
        assert_eq!(stop("a1892b93e88999a7d"), "Stopped general-purpose");
        assert_eq!(stop("bq3x9k2f1"), "Stopped a background task");
    }

    #[test]
    fn agents_a_step_cannot_name_are_counted() {
        let listed = |id: &str| (id == "thread-a").then(|| "reviewer".to_owned());
        let agents = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        let phrase = |ids: &[&str]| agents_phrase(&agents(ids), &listed);
        assert_eq!(phrase(&["thread-a"]), "reviewer");
        assert_eq!(
            phrase(&["thread-a", "019a4c2e-7f10-7c3e-9b1d-2f5e8a6c4d01"]),
            "reviewer and another agent"
        );
        assert_eq!(
            phrase(&["019a4c2e-7f10", "019a4c2e-7f11", "thread-a"]),
            "reviewer and 2 other agents"
        );
        assert_eq!(phrase(&["019a4c2e-7f10", "019a4c2e-7f11"]), "2 agents");
        // A `cagents` agent the conversation does not list is known only by
        // its ID, an address rather than a name, so it is counted too.
        assert_eq!(phrase(&["95fcd1b9e0aa"]), "an agent");
    }

    #[test]
    fn a_message_taken_as_a_run_reads_as_queued_or_delivered_and_an_unknown_end_is_unconfirmed() {
        let word = |arrival| {
            let status = received(arrival);
            (status.text.into_owned(), status.tone == Tone::Warning)
        };
        for waiting in [Arrival::Queued, Arrival::Behind, Arrival::NoSlot] {
            assert_eq!(word(waiting), ("Queued".to_owned(), false));
        }
        for given in [Arrival::Started, Arrival::Ended, Arrival::Read] {
            assert_eq!(word(given), ("Delivered".to_owned(), false));
        }
        assert_eq!(word(Arrival::Unknown), ("Not confirmed".to_owned(), true));
        assert_eq!(
            received(Arrival::Unknown).detail.as_deref(),
            Some(arrival(Arrival::Unknown))
        );
    }

    #[test]
    fn a_message_a_conversation_already_received_reads_as_delivered_with_how() {
        for given in [Arrival::Steered, Arrival::Prompted] {
            let status = received(given);
            assert_eq!(status.text, "Delivered");
            assert_eq!(status.detail.as_deref(), Some(arrival(given)));
        }
        assert_eq!(received(Arrival::WhenIdle).text, "Queued");
    }

    #[test]
    fn a_message_left_in_a_terminal_sessions_inbox_does_not_read_as_delivered() {
        let status = received(Arrival::Inbox);
        assert_eq!(status.text, "In inbox");
        assert_eq!(status.mark, Some(disclosure::Mark::Pending));
        assert_eq!(status.detail.as_deref(), Some(arrival(Arrival::Inbox)));
    }

    #[test]
    fn a_message_a_terminal_agents_hook_takes_reads_as_queued() {
        for hooked in [Arrival::Hooked, Arrival::HookedWhenWorking] {
            let status = received(hooked);
            assert_eq!(status.text, "Queued");
            assert_eq!(status.mark, Some(disclosure::Mark::Pending));
            assert_eq!(status.detail.as_deref(), Some(arrival(hooked)));
        }
    }

    #[test]
    fn a_rows_text_reads_as_the_message_without_its_markdown() {
        let message = "The checkout moved, so **a few things** need to follow it:\n\n\
            1. The repository is now at `/srv/repos/t3code`.\n\
            2. Re-run `pnpm install` [there](https://example.com).\n\n\
            - keep `.env.local`\n\n\
            ```sh\ncd /srv/repos/t3code\n```\n\nThen report back.";
        assert_eq!(
            plain(message),
            "The checkout moved, so a few things need to follow it:\n\n\
             1. The repository is now at /srv/repos/t3code.\n\
             2. Re-run pnpm install there.\n\n\
             • keep .env.local\n\n\
             cd /srv/repos/t3code\n\n\
             Then report back."
        );
        assert_eq!(
            one_line_of(&plain(message)),
            "The checkout moved, so a few things need to follow it: 1. The repository is \
             now at /srv/repos/t3code. 2. Re-run pnpm install there. • keep .env.local cd \
             /srv/repos/t3code Then report back."
        );
        // Only what a tooltip can show is read.
        assert!(plain(&"word ".repeat(10_000)).len() <= 4 * TIP_CHARS);
    }

    #[test]
    fn launches_describe_only_what_was_reported() {
        let mut spawn = Spawn::default();
        let mut reading = Coordination {
            kind: Kind::Spawn(spawn.clone()),
            outcome: Default::default(),
            subagents: Vec::new(),
            cli: false,
            sequence: None,
        };
        assert_eq!(spawn_details(&reading, &spawn, None), "");
        assert_eq!(
            spawn_details(&reading, &spawn, Some("gpt-child-reported")),
            "gpt-child-reported"
        );
        spawn.agents.push(crate::chat::coordination::Delegate {
            name: String::new(),
            kind: "general-purpose".into(),
            description: "Relocate the repo".into(),
            prompt: Text::Inline("Move it".into()),
        });
        assert_eq!(spawn_details(&reading, &spawn, None), "general-purpose");
        spawn.agents.clear();
        reading.cli = true;
        assert_eq!(spawn_details(&reading, &spawn, None), "cagents agent");
        spawn.provider = "codex".into();
        spawn.model = "gpt-reported".into();
        spawn.effort = "low".into();
        let channel = crate::model::ChannelId::new();
        spawn.channel = Some(channel);
        assert_eq!(
            spawn_details(&reading, &spawn, None),
            "cagents agent · codex · gpt-reported · low",
            "a channel's ID is no name to show"
        );
        spawn.placement = Some(crate::agent_execution::Placement::Worktree {
            repository: "/repo".into(),
            path: "/repo/tree".into(),
        });
        spawn.directory = "/repo".into();
        assert_eq!(
            spawn_details(&reading, &spawn, None),
            "cagents agent · codex · gpt-reported · low · Worktree view /repo/tree · in /repo"
        );
    }

    #[test]
    fn a_rows_tooltip_names_a_cut_agent_whole_and_where_several_agents_open() {
        let row = |label: &str, shown: &str, open: Option<Opens>, state: RowStatus| Row {
            place: None,
            glyph: Icon::Send,
            verb: "Message to".into(),
            label: label.to_owned(),
            shown: shown.to_owned(),
            tag: String::new(),
            preview: "The repo is now at /srv".to_owned(),
            quoted: true,
            agent_type: None,
            full: "The repo is now at /srv/repos/t3code.".to_owned(),
            state,
            elapsed: None,
            open,
            several: false,
            copy: "Copy message",
        };
        let long = "Relocate the t3code checkout and every worktree";
        let shown = Runtime::short_description(long, super::super::agents::NAMESAKE_CHARS);
        let opens = row(
            long,
            &shown,
            Some(Opens::Session("95fcd1b9".into())),
            RowStatus::plain("Queued", disclosure::Mark::Pending),
        );
        let (tip, name) = opens.described();
        let tip = tip.plain();
        assert_eq!(
            tip,
            format!("Message to {long}\nThe repo is now at /srv/repos/t3code.")
        );
        assert_eq!(
            name,
            format!("Message to {long} · Queued · The repo is now at /srv")
        );
        // A short name is named whole too: the row may still fade it where
        // the pane runs short.
        let (tip, _) = row(
            "reviewer",
            "reviewer",
            opens.open.clone(),
            RowStatus::plain("Queued", disclosure::Mark::Pending),
        )
        .described();
        let tip = tip.plain();
        assert_eq!(
            tip,
            "Message to reviewer\nThe repo is now at /srv/repos/t3code."
        );

        // A row with no agent to open gives the outcome's reason.
        let refused = || RowStatus {
            detail: Some("No agent named 'release-notes' is reachable.".into()),
            ..RowStatus::error("Not sent")
        };
        let (tip, name) = row("release-notes", "release-notes", None, refused()).described();
        let tip = tip.plain();
        assert_eq!(
            tip,
            "Message to release-notes\n\
             Not sent: No agent named 'release-notes' is reachable.\n\
             The repo is now at /srv/repos/t3code."
        );
        assert_eq!(
            name,
            "Message to release-notes · Not sent · No agent named 'release-notes' is \
             reachable. · The repo is now at /srv"
        );
        // One that reached several agents does not claim there is none.
        let several = Row {
            several: true,
            ..row(
                "Docs, Tests",
                "Docs, Tests",
                None,
                RowStatus::plain("Delivered", disclosure::Mark::Finished),
            )
        };
        assert!(several.described().0.plain().contains(OPENS_SEVERAL));
    }

    /// A row names an agent as its tab does, so two whose tasks a tab cuts
    /// to one text keep the number that tells them apart; a session it
    /// messaged keeps the ID that tells it apart, however long its title.
    #[test]
    fn a_rows_name_keeps_what_tells_its_agent_apart() {
        let (mut runtime, _handle) = super::super::view::prepared_runtime_for_test(&[]);
        let task = "Investigate the flaky test in the parser module";
        let agent = |id: &str| chat::Subagent {
            id: id.into(),
            kind: task.into(),
            description: task.into(),
            status: ToolStatus::Running,
            model: None,
            waiting: false,
            detail: String::new(),
            background: true,
            items: Vec::new(),
        };
        std::sync::Arc::make_mut(&mut runtime.snapshot).subagents =
            vec![agent("toolu_first"), agent("toolu_second")];
        let second = &runtime.snapshot.subagents[1];
        let tab = runtime.child_label(second, super::super::agents::NAMESAKE_CHARS);
        assert!(tab.ends_with(" 2"), "{tab}");
        // The row has room for more of the name than the tab, and keeps the
        // number apart from it, whole where the name fades.
        assert_eq!(
            runtime.row_agent_name(second),
            (task.to_owned(), " 2".to_owned())
        );

        let titled = Recipient {
            name: "A session whose title runs on well past a row".into(),
            session: Some("95fcd1b9e3a4".into()),
            live: true,
        };
        // The row shows a session's title alone, and a session with none by
        // its short ID, which tells it apart.
        let shown = titled.shown();
        assert!(!shown.contains("95fcd1b9"), "{shown}");
        assert!(shown.chars().count() <= LABEL_CHARS + 1, "{shown}");
        let untitled = Recipient {
            name: String::new(),
            ..titled
        };
        assert_eq!(untitled.shown(), "session 95fcd1b9");
        // A phrase the row draws whole.
        let report = Recipient {
            name: "the conversation that started it".into(),
            session: None,
            live: false,
        };
        assert_eq!(report.shown(), report.name);
    }
}
