//! What became of a message that Codex never recorded: a hook refused it, or
//! its turn was stopped first. Also what a person's hooks did otherwise that
//! the conversation would not show.
//!
//! Hooks run around a turn, and Codex reports each in a notification of its
//! own rather than as an item. Most did their work quietly, and need no row.
//! One that refused something does: Codex drops a message a hook blocked
//! without recording it, and starts no item for a tool call one blocked, so
//! neither would leave a trace. Nor would a message that a stop overtakes:
//! Codex took it, and lets it go unread.
use super::*;
use crate::chat::runtime::Rejection;

/// How many ended turns are remembered. One matters only if it ended before
/// Codex answered the message that started it.
const OVER_KEPT: usize = 16;

/// The messages handed to Codex that it has not yet recorded as items, so one
/// that a hook refuses, or a stop overtakes, can still be shown.
#[derive(Default)]
pub(super) struct Submissions {
    /// The running turn, or the one to start next.
    turn: Turn,
    /// The turns before it with refusals not yet told, or that may have taken
    /// a message from the queue, oldest first.
    ended: Vec<Turn>,
    /// What Codex's queue holds, in its order.
    queued: Vec<Queued>,
    /// What left the queue unasked, for a turn not yet seen to start.
    departed: Vec<Submission>,
    /// Messages whose turn ended before Codex answered for them.
    unanswered: Vec<Left>,
    /// How the last turns ended, oldest first.
    over: VecDeque<Over>,
    /// Turns Codex named in an answer before their `turn/started` arrived,
    /// each consumed once its turn starts or ends.
    awaited_starts: VecDeque<String>,
    /// Whether Codex names the messages it records. Until it has named one, a
    /// message it named nowhere may still have been read.
    names: bool,
    /// Whether the message whose hooks run now was refused. Several hooks can
    /// refuse one.
    refused: bool,
}

/// What one turn was given. Codex takes its messages in order and runs their
/// hooks one message at a time.
#[derive(Default)]
struct Turn {
    /// Oldest first.
    taken: Vec<Submission>,
    first: First,
    /// Its refusals not yet told.
    held: Vec<Refusal>,
    /// Set once it has ended.
    over: Option<Over>,
    /// The items that recorded one of its messages without naming it. Codex
    /// repeats an item as it starts and completes, and as the turn ends.
    unnamed: Vec<String>,
}

#[derive(Clone)]
struct Over {
    turn: String,
    /// One that ends by itself records what it was given first, but for what
    /// a hook refused.
    stopped: bool,
    /// The thread closed, so no later turn will say what became of a message.
    closed: bool,
}

/// What is known of a turn's first message.
#[derive(Default, PartialEq)]
enum First {
    /// It heads what the turn took.
    #[default]
    Known,
    /// It may have come from the queue: nothing here was sent for the turn,
    /// and no listing since it started says whether one left. Codex also
    /// starts turns of its own.
    Unsettled,
    /// It may be one that left the queue, and no listing will say.
    Unnamed,
}

impl Turn {
    /// Its refusals, each with the message it is of where that is known and
    /// not yet shown. A first message that may have left the queue goes
    /// unnamed rather than be taken for one sent after it.
    fn tell(&mut self, queued: &mut [Queued]) -> Vec<(Refusal, Option<Submission>)> {
        let first = std::mem::take(&mut self.first);
        if first == First::Unsettled
            && let Some(head) = queued.iter_mut().find(|queued| !queued.told)
        {
            head.told = true;
        }
        let mut unnamed = first != First::Known;
        std::mem::take(&mut self.held)
            .into_iter()
            .map(|refusal| {
                let named = refusal.first && !std::mem::take(&mut unnamed);
                let message = named
                    .then(|| {
                        self.taken
                            .iter()
                            .position(|sent| !sent.starts_another(&refusal.turn))
                    })
                    .flatten()
                    .map(|index| self.taken.remove(index));
                (refusal, message)
            })
            .collect()
    }
}

struct Submission {
    /// The `clientUserMessageId` Codex records it under.
    client: String,
    /// The request that carried it, until Codex answers.
    request: Option<String>,
    /// What the person wrote, or `None` for another agent's message.
    input: Option<Vec<Value>>,
    /// The turn it was steered into, or that Codex says it started.
    turn: Option<String>,
    /// Whether Codex says that it started `turn`.
    starts: bool,
}

/// A message its turn ended without recording.
struct Left {
    submission: Submission,
    over: Over,
}

/// What the conversation has yet to hear of a message.
enum Told {
    Blocked(Refusal, Option<Submission>),
    Left(Left),
}

/// A hook's refusal of a message.
struct Refusal {
    turn: String,
    reasons: String,
    /// Whether it is the first of its message's hooks to refuse it.
    first: bool,
}

pub(super) struct Queued {
    id: String,
    submission: Submission,
    /// Whether it may be one whose refusal was told without naming it, so
    /// that it stands for no later one.
    told: bool,
}

impl Queued {
    pub(super) fn read(entry: &Value) -> Result<Self, String> {
        Ok(Self {
            id: string(entry, "id")?.to_owned(),
            submission: Submission {
                client: entry["clientUserMessageId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                request: None,
                input: Some(array(entry, "input")?.clone()),
                turn: None,
                starts: false,
            },
            told: false,
        })
    }
}

impl Submissions {
    pub(super) fn sent(&mut self, client: String, request: String, input: Vec<Value>) {
        self.turn.taken.push(Submission {
            client,
            request: Some(request),
            input: Some(input),
            turn: None,
            starts: false,
        });
    }

    /// `input` is what the person wrote, or `None` for another agent's
    /// message.
    pub(super) fn steered(
        &mut self,
        turn: String,
        client: String,
        request: String,
        input: Option<Vec<Value>>,
    ) {
        self.turn.taken.push(Submission {
            client,
            request: Some(request),
            input,
            turn: Some(turn),
            starts: false,
        });
    }

    fn turns(&mut self) -> impl Iterator<Item = &mut Turn> {
        self.ended.iter_mut().chain([&mut self.turn])
    }

    /// The request `request` carries its message under another ID.
    pub(super) fn renamed(&mut self, request: &str, client: &str) {
        for sent in self.turns().flat_map(|turn| &mut turn.taken) {
            if sent.request.as_deref() == Some(request) {
                client.clone_into(&mut sent.client);
            }
        }
    }

    /// Codex turned the request itself down, which its own error says.
    pub(super) fn turned_down(&mut self, request: &str) {
        for turn in self.turns() {
            turn.taken
                .retain(|sent| sent.request.as_deref() != Some(request));
        }
        self.unanswered
            .retain(|left| left.submission.request.as_deref() != Some(request));
    }

    /// Codex took the message `request` carried, for the turn `started` where
    /// it starts one. Returned if its turn has ended without it.
    fn answered(&mut self, request: &str, started: Option<&str>) -> Option<Left> {
        let asked = |sent: &Submission| sent.request.as_deref() == Some(request);
        if let Some(sent) = self.turn.taken.iter_mut().find(|sent| asked(sent)) {
            sent.answered(started);
            return None;
        }
        for ended in &mut self.ended {
            let Some(index) = ended.taken.iter().position(asked) else {
                continue;
            };
            ended.taken[index].answered(started);
            if ended
                .over
                .as_ref()
                .is_some_and(|over| ended.taken[index].starts_another(&over.turn))
            {
                let submission = ended.taken.remove(index);
                return self.started_another(submission);
            }
            return None;
        }
        let index = self
            .unanswered
            .iter()
            .position(|left| asked(&left.submission))?;
        let mut left = self.unanswered.remove(index);
        left.submission.answered(started);
        if left.over.closed || !left.submission.starts_another(&left.over.turn) {
            return Some(left);
        }
        self.started_another(left.submission)
    }

    /// The turn that ended without this message was not the one it started, as
    /// when Codex went on with a goal first. Returned if its own is over too.
    fn started_another(&mut self, submission: Submission) -> Option<Left> {
        let over = submission
            .turn
            .as_deref()
            .and_then(|turn| self.ended_as(turn))
            .cloned();
        if let Some(over) = over {
            return Some(Left { submission, over });
        }
        // It is the first its turn takes, ahead of any steered into that.
        self.turn.taken.insert(0, submission);
        None
    }

    /// How `turn` ended, if it did lately.
    fn ended_as(&self, turn: &str) -> Option<&Over> {
        self.over.iter().find(|over| over.turn == turn)
    }

    /// The first word on a turn stands: a late answer has it end once more,
    /// without always knowing how.
    fn remember(&mut self, over: &Over) {
        if self.ended_as(&over.turn).is_some() {
            return;
        }
        if self.over.len() == OVER_KEPT {
            self.over.pop_front();
        }
        self.over.push_back(over.clone());
    }

    /// What the person sent that Codex has yet to record, oldest first, but
    /// for what waits in its queue.
    pub(super) fn unread(&self) -> Vec<chat::QueuedMessage> {
        self.ended
            .iter()
            .flat_map(|turn| &turn.taken)
            .chain(self.unanswered.iter().map(|left| &left.submission))
            .chain(&self.turn.taken)
            .chain(&self.departed)
            .filter_map(Submission::message)
            .collect()
    }

    /// Whether another agent's steered message waits for Codex to record it.
    pub(super) fn courier_unread(&self) -> bool {
        self.ended
            .iter()
            .chain([&self.turn])
            .flat_map(|turn| &turn.taken)
            .chain(self.unanswered.iter().map(|left| &left.submission))
            .any(Submission::is_courier)
    }

    fn recorded(&mut self, client: &str) {
        self.names = true;
        for turn in self.turns() {
            turn.taken.retain(|sent| sent.client != client);
        }
        // One from the queue is the first its turn records, so another
        // recorded in its place shows it left the queue some other way.
        if self.turn.taken.first().is_some_and(Submission::is_queued) {
            self.turn.taken.remove(0);
        }
        self.departed.retain(|sent| sent.client != client);
        self.unanswered
            .retain(|left| left.submission.client != client);
        let waiting = self.queued.len();
        self.queued
            .retain(|queued| queued.submission.client != client);
        if self.queued.len() < waiting {
            self.turn.first = First::Known;
        }
    }

    /// A message Codex recorded without its name, as an older one does. The
    /// words tell which it was.
    fn recorded_unnamed(&mut self, item: &Value) {
        let id = item["id"].as_str().unwrap_or_default();
        let recorded = words(item["content"].as_array().map_or(&[], Vec::as_slice));
        let Turn { taken, unnamed, .. } = &mut self.turn;
        if !recorded.is_empty()
            && !unnamed.iter().any(|known| known == id)
            && let Some(index) = taken.iter().position(|sent| {
                sent.input
                    .as_deref()
                    .is_some_and(|input| words(input) == recorded)
            })
        {
            taken.remove(index);
            unnamed.push(id.to_owned());
        }
    }

    /// The message at the head of Codex's queue, as last listed.
    pub(super) fn next_queued(&self) -> Option<&str> {
        self.queued.first().map(|queued| queued.id.as_str())
    }

    /// Whether the queue, as last listed, holds a message of `clients`.
    pub(super) fn queued_any(&self, clients: &[String]) -> bool {
        self.queued
            .iter()
            .any(|queued| clients.contains(&queued.submission.client))
    }

    /// Codex's whole queue, as it stands now.
    pub(super) fn listed(&mut self, listing: Vec<Queued>) {
        let mut gone = std::mem::replace(&mut self.queued, listing)
            .into_iter()
            .filter(|old| !old.told && !self.queued.iter().any(|queued| queued.id == old.id))
            .map(|old| old.submission)
            .collect::<std::collections::VecDeque<_>>();
        let unsettled = |turn: &&mut Turn| turn.first == First::Unsettled;
        let mut spare = self
            .turns()
            .filter(unsettled)
            .count()
            .saturating_sub(gone.len());
        for turn in self.turns().filter(unsettled) {
            // With fewer gone than turns that may have taken one, Codex
            // started some itself. Which is unknown, so the latest are
            // taken to be the queue's, and what the others refused goes
            // unnamed.
            if spare > 0 && !gone.is_empty() {
                spare -= 1;
                turn.first = First::Unnamed;
                continue;
            }
            turn.first = First::Known;
            if let Some(first) = gone.pop_front() {
                // Ahead of any sent into the turn since.
                turn.taken.insert(0, first);
            }
        }
        self.departed.extend(gone);
    }

    pub(super) fn removed(&mut self, id: &str) {
        self.queued.retain(|queued| queued.id != id);
    }

    /// Remembers a turn Codex named in its answer before `turn/started`.
    pub(super) fn await_start(&mut self, turn: &str) {
        if self.awaited_starts.iter().any(|awaited| awaited == turn) {
            return;
        }
        if self.awaited_starts.len() == OVER_KEPT {
            self.awaited_starts.pop_front();
        }
        self.awaited_starts.push_back(turn.to_owned());
    }

    /// Consumes a remembered start for `turn`, returning whether one was
    /// awaited.
    pub(super) fn take_awaited_start(&mut self, turn: &str) -> bool {
        let Some(index) = self
            .awaited_starts
            .iter()
            .position(|awaited| awaited == turn)
        else {
            return false;
        };
        self.awaited_starts.remove(index);
        true
    }

    /// Whether only a listing of the queue asked for from now on can say what
    /// the turn was given.
    pub(super) fn turn_started(&mut self, turn: &str) -> bool {
        let mut departed = std::mem::take(&mut self.departed);
        self.turn.first = First::Known;
        if !self.turn.taken.iter().all(|sent| sent.starts_another(turn)) {
            return false;
        }
        if !departed.is_empty() {
            self.turn.taken.insert(0, departed.remove(0));
        } else if !self.queued.is_empty() {
            self.turn.first = First::Unsettled;
        }
        self.turn.first == First::Unsettled
    }

    fn turn_ended(&mut self, over: Over) {
        self.take_awaited_start(&over.turn);
        self.remember(&over);
        let mut turn = std::mem::take(&mut self.turn);
        // One that starts a turn still to come waits for that.
        let waits = |sent: &mut Submission| {
            sent.starts_another(&over.turn)
                && sent
                    .turn
                    .as_deref()
                    .is_some_and(|turn| self.ended_as(turn).is_none())
        };
        self.turn.taken = turn.taken.extract_if(.., waits).collect();
        turn.over = Some(over);
        self.departed.clear();
        if !turn.held.is_empty() || turn.first == First::Unsettled || !turn.taken.is_empty() {
            self.ended.push(turn);
        }
    }

    /// A turn ended without having been known for the one under way: only
    /// what was sent for it by name is its own.
    fn other_turn_ended(&mut self, over: Over) -> Vec<Told> {
        self.take_awaited_start(&over.turn);
        self.remember(&over);
        let its = |sent: &mut Submission| sent.turn.as_deref() == Some(over.turn.as_str());
        let left = self.turn.taken.extract_if(.., its).collect();
        self.leave(left, &over)
    }

    /// What can be told of the messages a turn left. Codex can still turn one
    /// down that it has yet to answer for.
    fn leave(&mut self, taken: Vec<Submission>, over: &Over) -> Vec<Told> {
        let (unanswered, left): (Vec<_>, Vec<_>) = taken
            .into_iter()
            .map(|submission| Left {
                submission,
                over: over.clone(),
            })
            .partition(|left| left.submission.request.is_some());
        self.unanswered.extend(unanswered);
        left.into_iter().map(Told::Left).collect()
    }

    /// The thread closed. Returns what can be told, and keeps only the
    /// messages whose answers can still come.
    fn abandoned(&mut self, turn: &str) -> Vec<Told> {
        let mut told = self.settled(true);
        let closed = std::mem::take(self);
        self.unanswered = closed.unanswered;
        for left in &mut self.unanswered {
            left.over.closed = true;
        }
        let over = Over {
            turn: turn.to_owned(),
            stopped: true,
            closed: true,
        };
        told.extend(self.leave(closed.turn.taken, &over));
        told
    }

    /// A message's hooks all start before any of them ends.
    fn hooks_started(&mut self) {
        self.refused = false;
    }

    /// Whether a refusal waits for a listing of the queue.
    fn waiting(&self) -> bool {
        self.turn.first == First::Unsettled || !self.ended.is_empty()
    }

    /// What can be told now, in order: that of the turns up to the first the
    /// queue has yet to settle, or of all when it won't.
    fn settled(&mut self, unlisted: bool) -> Vec<Told> {
        let blocked = |(refusal, message)| Told::Blocked(refusal, message);
        let mut told = Vec::new();
        while let Some(turn) = self.ended.first_mut() {
            if turn.first == First::Unsettled && !unlisted {
                return told;
            }
            told.extend(turn.tell(&mut self.queued).into_iter().map(blocked));
            let Turn { taken, over, .. } = self.ended.remove(0);
            if let Some(over) = over {
                told.extend(self.leave(taken, &over));
            }
        }
        // With none held, a later refusal asks the queue again.
        if !self.turn.held.is_empty() && (unlisted || self.turn.first != First::Unsettled) {
            told.extend(self.turn.tell(&mut self.queued).into_iter().map(blocked));
        }
        told
    }
}

impl Submission {
    /// The person's message: what they typed and the files with it, without
    /// the names cagents gives those. `None` for another agent's.
    fn message(&self) -> Option<chat::QueuedMessage> {
        let mut typed = None;
        let mut attachments = Vec::new();
        for (index, part) in self.input.as_ref()?.iter().enumerate() {
            let text = part["text"].as_str();
            match part["type"].as_str() {
                Some("text") => {
                    let file = text.and_then(super::super::file_references::path);
                    match file {
                        Some(path) => attachments.push(Attachment::file(path)),
                        None if index == 0 => typed = text,
                        None => {}
                    }
                }
                Some("localImage" | "image") => {
                    attachments.push(Attachment::file(part["path"].as_str().unwrap_or_default()))
                }
                _ => {}
            }
        }
        let mut message =
            chat::QueuedMessage::new(self.client.clone(), typed.unwrap_or_default().to_owned());
        message.attachments = attachments;
        Some(message)
    }

    fn is_courier(&self) -> bool {
        self.input.is_none()
    }

    fn answered(&mut self, started: Option<&str>) {
        self.request = None;
        if let Some(started) = started {
            self.turn = Some(started.to_owned());
            self.starts = true;
        }
    }

    /// Whether Codex says that it started a turn, and not `turn`.
    fn starts_another(&self, turn: &str) -> bool {
        self.starts && self.turn.as_deref() != Some(turn)
    }

    /// Nothing here sent it for a turn.
    fn is_queued(&self) -> bool {
        self.request.is_none() && self.turn.is_none()
    }
}

/// What a message says, its images aside.
fn words(content: &[Value]) -> String {
    content
        .iter()
        .filter_map(|part| part["text"].as_str())
        .collect()
}

const MESSAGE_BLOCKED: &str = "A hook blocked this message";
const MESSAGE_UNREAD: &str =
    "Codex was stopped before it read this message. Send it again if you still want it.";
/// Nothing says whether Codex read the message.
const MESSAGE_UNCONFIRMED: &str = "Codex may not have read this message before it stopped. \
    Check the conversation before you send it again.";

fn sentence(refused: &str, reasons: &str) -> Event {
    session_notice(if reasons.is_empty() {
        format!("{refused}.")
    } else {
        format!("{refused}: {reasons}")
    })
}

/// How a turn's hook refused, as a sentence before its reason.
fn refusal(event: &str, status: &str) -> Option<&'static str> {
    Some(match (event, status) {
        ("userPromptSubmit", "blocked" | "stopped") => MESSAGE_BLOCKED,
        ("preToolUse", "blocked") => "A hook blocked a tool call",
        ("permissionRequest", "blocked") => "A hook refused an approval",
        ("preCompact", "blocked" | "stopped") => "A hook stopped the compaction",
        // One that blocks the end of a turn asks the agent to go on, which
        // the hook's own row in the turn says.
        (_, "stopped") => "A hook stopped the turn",
        _ => return None,
    })
}

impl Codex {
    pub(super) fn hook_started(&mut self, params: &Value) {
        if params["run"]["eventName"] == "userPromptSubmit" {
            self.submissions.hooks_started();
        }
    }

    pub(super) fn hook_completed(&mut self, params: &Value, step: &mut Step) -> Result<(), String> {
        let run = &params["run"];
        let event = run["eventName"].as_str().unwrap_or_default();
        let Some(refused) = refusal(event, run["status"].as_str().unwrap_or_default()) else {
            return Ok(());
        };
        let reasons = run["entries"]
            .as_array()
            .into_iter()
            .flatten()
            // What a hook adds for the model alone.
            .filter(|entry| entry["kind"] != "context")
            .filter_map(|entry| entry["text"].as_str())
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if event != "userPromptSubmit" {
            step.events.push(sentence(refused, &reasons));
            return Ok(());
        }
        let first = !std::mem::replace(&mut self.submissions.refused, true);
        self.submissions.turn.held.push(Refusal {
            turn: params["turnId"].as_str().unwrap_or("hook").to_owned(),
            reasons,
            first,
        });
        if self.submissions.waiting() {
            if self.queue_available {
                return self.read_queue(step);
            }
            return self.queue_unlisted(step);
        }
        self.tell_blocked_messages(step)
    }

    /// Nothing will say what left the queue: its listing failed, or the
    /// thread closed.
    pub(super) fn queue_unlisted(&mut self, step: &mut Step) -> Result<(), String> {
        let told = self.submissions.settled(true);
        self.tell(told, step)
    }

    pub(super) fn tell_blocked_messages(&mut self, step: &mut Step) -> Result<(), String> {
        let told = self.submissions.settled(false);
        self.tell(told, step)
    }

    /// Codex recorded `item`, so it has the message it is of.
    pub(super) fn message_recorded(&mut self, item: &Value) {
        if item["type"] != "userMessage" {
            return;
        }
        let Some(client) = item["clientId"].as_str() else {
            self.submissions.recorded_unnamed(item);
            return;
        };
        let courier = self.submissions.courier_unread();
        self.submissions.recorded(client);
        if courier && !self.submissions.courier_unread() {
            self.courier.accept();
        }
    }

    /// Codex took the message `request` carried, for the turn `started` where
    /// it starts one.
    pub(super) fn message_taken(
        &mut self,
        request: &str,
        started: Option<&str>,
        step: &mut Step,
    ) -> Result<(), String> {
        let left = self.submissions.answered(request, started);
        self.tell(left.map(Told::Left).into_iter().collect(), step)
    }

    /// `turn` is over. `current` is whether it was the one under way.
    pub(super) fn messages_turn_ended(
        &mut self,
        turn: &str,
        stopped: bool,
        current: bool,
        step: &mut Step,
    ) -> Result<(), String> {
        let over = Over {
            turn: turn.to_owned(),
            stopped,
            closed: false,
        };
        if !current {
            let told = self.submissions.other_turn_ended(over);
            return self.tell(told, step);
        }
        self.submissions.turn_ended(over);
        self.tell_blocked_messages(step)
    }

    /// The thread closed, and nothing will say what became of the messages
    /// Codex had yet to record.
    pub(super) fn messages_abandoned(&mut self, turn: &str, step: &mut Step) -> Result<(), String> {
        // What a closed thread was given may be in the record it leaves, so
        // none of it is called unread.
        let told = self.submissions.abandoned(turn);
        self.tell(told, step)
    }

    /// Codex keeps nothing of a message a hook blocked or a stop overtook, so
    /// the text the person wrote is shown from what was sent.
    fn tell(&mut self, told: Vec<Told>, step: &mut Step) -> Result<(), String> {
        for told in told {
            match told {
                Told::Blocked(refusal, message) => {
                    let mut blocked = MESSAGE_BLOCKED;
                    match message.map(|message| message.input) {
                        Some(Some(input)) => {
                            show_message("blocked", input, &refusal.turn, step)?;
                        }
                        Some(None) => {
                            blocked = "A hook blocked a message from another agent";
                            // Codex took it, and it would be blocked again.
                            self.courier.accept();
                        }
                        None => {}
                    }
                    step.events.push(sentence(blocked, &refusal.reasons));
                }
                Told::Left(Left { submission, over }) => {
                    let known = self.submissions.names;
                    let stopped = over.stopped.then_some(over.turn);
                    match (submission.input, stopped) {
                        (Some(input), Some(turn)) => {
                            show_message("unread", input, &turn, step)?;
                            let unread = if known {
                                MESSAGE_UNREAD
                            } else {
                                MESSAGE_UNCONFIRMED
                            };
                            step.events.push(session_notice(unread.into()));
                        }
                        (Some(_), None) => {}
                        (None, stopped) => {
                            self.courier.settle(
                                match stopped {
                                    None => Ok(()),
                                    Some(_) if known => Err(Rejection::Refused(
                                        "Codex was stopped before it read the message".into(),
                                    )),
                                    Some(_) => Err(Rejection::Unacknowledged(
                                        "Codex stopped without saying whether it read the message"
                                            .into(),
                                    )),
                                },
                                None,
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn show_message(kind: &str, input: Vec<Value>, turn: &str, step: &mut Step) -> Result<(), String> {
    let message = json!({
        "type": "userMessage",
        "id": format!("{kind}-{}", uuid::Uuid::new_v4()),
        "content": input,
    });
    step.events.extend(
        parse_item(&message, true, turn)?
            .into_iter()
            .map(Event::Item),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::tests::adapter;
    use super::*;

    fn hook(adapter: &mut Codex, event: &str, status: &str, entries: Value) -> Vec<(Role, String)> {
        adapter
            .receive(json!({"method":"hook/completed","params":{
                "threadId":"thread-exact","turnId":"turn-1",
                "run":{"id":"run","eventName":event,"status":status,"entries":entries},
            }}))
            .unwrap()
            .events
            .into_iter()
            .map(|event| match event {
                Event::Item(Item {
                    role,
                    content: ItemContent::Text { text, .. },
                    ..
                }) => (role, text),
                other => panic!("unexpected {other:?}"),
            })
            .collect()
    }

    fn send(adapter: &mut Codex, text: &str, mode: PromptMode) -> Value {
        adapter
            .command(Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode,
            })
            .unwrap()
            .writes
            .remove(0)
    }

    fn started(adapter: &mut Codex) {
        adapter
            .receive(json!({"method":"hook/started","params":{
                "threadId":"thread-exact","turnId":"turn-1",
                "run":{"id":"run","eventName":"userPromptSubmit","status":"running","entries":[]},
            }}))
            .unwrap();
    }

    fn turn(adapter: &mut Codex, method: &str) {
        adapter
            .receive(json!({"method":method,"params":{"threadId":"thread-exact",
                "turn":{"id":"turn-1","status":"inProgress","items":[]}}}))
            .unwrap();
    }

    fn recorded(adapter: &mut Codex, request: &Value) {
        let params = &request["params"];
        adapter
            .receive(json!({"method":"item/completed","params":{
                "threadId":"thread-exact","turnId":"turn-1",
                "item":{"type":"userMessage","id":"u1","clientId":params["clientUserMessageId"],
                    "content":params["input"]},
            }}))
            .unwrap();
    }

    fn unread(adapter: &Codex) -> Vec<(String, usize)> {
        let chat::UnreadPrompts::Known(unread) = adapter.unread_prompts() else {
            panic!("what was steered is not known");
        };
        let message = |message: chat::QueuedMessage| (message.text, message.attachments.len());
        unread.into_iter().map(message).collect()
    }

    /// A steer shows nowhere until Codex records it, so what was sent and not
    /// yet read is told apart, without another agent's.
    #[test]
    fn what_the_person_steered_is_unread_until_codex_records_it() {
        let mut codex = adapter();
        codex.ready = true;
        assert!(unread(&codex).is_empty());
        let first = send(&mut codex, "first", PromptMode::Send);
        turn(&mut codex, "turn/started");
        recorded(&mut codex, &first);
        assert!(unread(&codex).is_empty());

        let steer = send(&mut codex, "don't push", PromptMode::Steer);
        let refused = send(&mut codex, "refused", PromptMode::Steer);
        assert_eq!(
            unread(&codex),
            [("don't push".to_owned(), 0), ("refused".to_owned(), 0)]
        );
        codex
            .receive(json!({"id":refused["id"],"error":{"code":-32600,"message":"too late"}}))
            .unwrap();
        assert_eq!(unread(&codex), [("don't push".to_owned(), 0)]);
        recorded(&mut codex, &steer);
        assert!(unread(&codex).is_empty());
    }

    #[test]
    fn an_unread_message_names_its_files_apart_from_its_words() {
        let input = |parts: Value| Submission {
            client: "c".into(),
            request: None,
            input: Some(parts.as_array().unwrap().clone()),
            turn: None,
            starts: false,
        };
        let file =
            super::super::super::file_references::caption(Path::new("/tmp/log.txt")).unwrap();
        let both = input(json!([
            {"type":"text","text":"Look at these"},
            {"type":"skill","name":"look","path":"/skills/look"},
            {"type":"localImage","path":"/tmp/shot.png"},
            {"type":"text","text":file},
        ]));
        let both = both.message().unwrap();
        assert_eq!((&*both.text, both.attachments.len()), ("Look at these", 2));
        let alone = input(json!([{"type":"localImage","path":"/tmp/shot.png"}]));
        let alone = alone.message().unwrap();
        assert_eq!((&*alone.text, alone.attachments.len()), ("", 1));
    }

    /// The message shown when a hook blocks the one whose hooks run now.
    fn blocked(adapter: &mut Codex) -> Option<String> {
        started(adapter);
        let mut rows = hook(adapter, "userPromptSubmit", "blocked", json!([]));
        assert_eq!(
            rows.pop(),
            Some((Role::System, "A hook blocked this message.".into()))
        );
        rows.pop().map(|(role, text)| {
            assert_eq!(role, Role::User);
            text
        })
    }

    #[test]
    fn a_message_a_hook_blocked_stays_with_its_reason() {
        let mut codex = adapter();
        send(&mut codex, "ship it", PromptMode::Send);
        started(&mut codex);
        let feedback = json!([{"kind":"feedback","text":"No deploys today\n"},
            {"kind":"context","text":"for the model"}]);
        assert_eq!(
            hook(&mut codex, "userPromptSubmit", "blocked", feedback.clone()),
            [
                (Role::User, "ship it".into()),
                (
                    Role::System,
                    "A hook blocked this message: No deploys today".into()
                ),
            ]
        );
        // A second hook refusing the same message doesn't repeat it.
        assert_eq!(
            hook(&mut codex, "userPromptSubmit", "blocked", feedback).len(),
            1
        );
    }

    #[test]
    fn a_blocked_message_is_told_from_the_others_of_its_turn() {
        let mut codex = adapter();
        send(&mut codex, "first", PromptMode::Send);
        turn(&mut codex, "turn/started");
        let second = send(&mut codex, "second", PromptMode::Steer);
        let refused = send(&mut codex, "refused", PromptMode::Steer);
        let third = send(&mut codex, "third", PromptMode::Steer);
        codex
            .receive(json!({"id":refused["id"],"error":{"code":-32600,"message":"No"}}))
            .unwrap();
        // Two hooks refuse the first.
        assert_eq!(blocked(&mut codex).as_deref(), Some("first"));
        assert_eq!(
            hook(&mut codex, "userPromptSubmit", "blocked", json!([])).len(),
            1
        );
        started(&mut codex);
        recorded(&mut codex, &second);
        assert_eq!(blocked(&mut codex).as_deref(), Some("third"));
        assert_ne!(
            second["params"]["clientUserMessageId"],
            third["params"]["clientUserMessageId"]
        );
        assert_eq!(blocked(&mut codex), None);
    }

    #[test]
    fn another_agents_message_is_not_taken_for_the_persons() {
        let mut codex = adapter();
        send(&mut codex, "first", PromptMode::Send);
        turn(&mut codex, "turn/started");
        assert_eq!(blocked(&mut codex).as_deref(), Some("first"));
        // Codex has answered the start.
        codex.pending.clear();
        codex
            .courier_steer(Command::Prompt {
                text: "from a peer".into(),
                attachments: Vec::new(),
                mode: PromptMode::Steer,
            })
            .unwrap();
        send(&mut codex, "mine", PromptMode::Steer);
        started(&mut codex);
        assert_eq!(
            hook(&mut codex, "userPromptSubmit", "blocked", json!([])),
            [(
                Role::System,
                "A hook blocked a message from another agent.".into()
            )]
        );
        assert_eq!(blocked(&mut codex).as_deref(), Some("mine"));
    }

    /// A turn under way whose first message Codex has recorded, naming it
    /// where `names`.
    fn working(names: bool) -> Codex {
        let mut codex = adapter();
        let first = send(&mut codex, "first", PromptMode::Send);
        turn(&mut codex, "turn/started");
        answer(&mut codex, &first);
        if names {
            recorded(&mut codex, &first);
        }
        codex
    }

    fn answer(codex: &mut Codex, request: &Value) -> Vec<String> {
        texts(
            codex
                .receive(json!({"id":request["id"],"result":{
                    "turn":{"id":"turn-1","status":"inProgress","items":[]}}}))
                .unwrap(),
        )
    }

    fn ended(codex: &mut Codex, status: &str, items: Value) -> Vec<String> {
        texts(
            codex
                .receive(
                    json!({"method":"turn/completed","params":{"threadId":"thread-exact",
                    "turn":{"id":"turn-1","status":status,"items":items}}}),
                )
                .unwrap(),
        )
    }

    /// Stops the turn after `turn-1`, whose message Codex recorded.
    fn next_turn_stopped(codex: &mut Codex) -> Vec<String> {
        let next = send(codex, "next", PromptMode::Send);
        for frame in [
            json!({"id":next["id"],"result":{
                "turn":{"id":"turn-2","status":"inProgress","items":[]}}}),
            json!({"method":"turn/started","params":{"threadId":"thread-exact",
                "turn":{"id":"turn-2","status":"inProgress","items":[]}}}),
        ] {
            codex.receive(frame).unwrap();
        }
        let item = json!({"type":"userMessage","id":"u2",
            "clientId":next["params"]["clientUserMessageId"],"content":next["params"]["input"]});
        texts(
            codex
                .receive(
                    json!({"method":"turn/completed","params":{"threadId":"thread-exact",
                    "turn":{"id":"turn-2","status":"interrupted","items":[item]}}}),
                )
                .unwrap(),
        )
    }

    /// How a turn ends by itself.
    fn finished() -> Over {
        Over {
            turn: "turn-1".into(),
            stopped: false,
            closed: false,
        }
    }

    fn turn_is(codex: &mut Codex, method: &str, id: &str, status: &str) -> Vec<String> {
        texts(
            codex
                .receive(json!({"method":method,"params":{"threadId":"thread-exact",
                    "turn":{"id":id,"status":status,"items":[]}}}))
                .unwrap(),
        )
    }

    /// Codex says that `request` started the turn `id`.
    fn starts(codex: &mut Codex, request: &Value, id: &str) -> Vec<String> {
        texts(
            codex
                .receive(json!({"id":request["id"],"result":{
                    "turn":{"id":id,"status":"inProgress","items":[]}}}))
                .unwrap(),
        )
    }

    /// Codex can go on with its goal just before it takes up a message. A
    /// Stop then ends the goal's turn, and the message's own still runs.
    #[test]
    fn a_message_outlasts_the_stop_of_another_turn() {
        for (answered_first, read) in [(true, true), (true, false), (false, true), (false, false)] {
            let mut codex = working(true);
            ended(&mut codex, "completed", json!([]));
            let next = send(&mut codex, "next", PromptMode::Send);
            if answered_first {
                assert!(starts(&mut codex, &next, "turn-3").is_empty());
            }
            turn_is(&mut codex, "turn/started", "turn-2", "inProgress");
            assert!(turn_is(&mut codex, "turn/completed", "turn-2", "interrupted").is_empty());
            if !answered_first {
                assert!(starts(&mut codex, &next, "turn-3").is_empty());
            }
            turn_is(&mut codex, "turn/started", "turn-3", "inProgress");
            if read {
                codex
                    .receive(json!({"method":"item/completed","params":{
                        "threadId":"thread-exact","turnId":"turn-3",
                        "item":{"type":"userMessage","id":"u3",
                            "clientId":next["params"]["clientUserMessageId"],
                            "content":next["params"]["input"]},
                    }}))
                    .unwrap();
            }
            let back: &[&str] = if read { &[] } else { &["next", MESSAGE_UNREAD] };
            assert_eq!(
                turn_is(&mut codex, "turn/completed", "turn-3", "interrupted"),
                back,
                "answered first: {answered_first}"
            );
            assert!(codex.submissions.turn.taken.is_empty());
            assert!(codex.submissions.unanswered.is_empty());
        }
    }

    /// The turn of a message Codex answered early is shown at work, can be
    /// stopped, and says when it ends.
    #[test]
    fn a_turn_named_before_it_began_is_the_one_under_way() {
        for answered in 0..3 {
            let mut codex = working(true);
            ended(&mut codex, "completed", json!([]));
            let next = send(&mut codex, "next", PromptMode::Send);
            for (at, (method, status)) in [
                ("turn/started", "inProgress"),
                ("turn/completed", "completed"),
            ]
            .into_iter()
            .enumerate()
            {
                if answered == at {
                    starts(&mut codex, &next, "turn-3");
                }
                turn_is(&mut codex, method, "turn-2", status);
            }
            if answered == 2 {
                starts(&mut codex, &next, "turn-3");
            }
            turn_is(&mut codex, "turn/started", "turn-3", "inProgress");
            assert_eq!(codex.turn(), Some("turn-3"), "answered at {answered}");
            let stop = codex.command(Command::Interrupt).unwrap();
            assert!(
                stop.writes.iter().any(|frame| {
                    frame["method"] == "turn/interrupt" && frame["params"]["turnId"] == "turn-3"
                }),
                "answered at {answered}"
            );
            let end = codex
                .receive(
                    json!({"method":"turn/completed","params":{"threadId":"thread-exact",
                    "turn":{"id":"turn-3","status":"interrupted","items":[]}}}),
                )
                .unwrap();
            assert!(!end.suppress_current_notification);
            assert!(
                end.events.iter().any(|event| matches!(
                    event,
                    Event::TurnFinished { key, .. }
                        if key.as_deref() == Some("codex:thread-exact:turn-3")
                )),
                "answered at {answered}"
            );
            assert!(codex.turn().is_none());
        }
    }

    /// An awaited turn still starts even if `named_turn` timed out or a later
    /// prompt's answer overwrote `named_turn`.
    #[test]
    fn a_named_turn_still_starts_after_named_turn_expires_or_is_superseded() {
        // Case 1: `named_turn` expired (e.g. after MODE_REPORT_WAIT) before `turn/started`.
        let mut codex = working(true);
        ended(&mut codex, "completed", json!([]));
        let next = send(&mut codex, "next", PromptMode::Send);
        turn_is(&mut codex, "turn/started", "turn-2", "inProgress");
        starts(&mut codex, &next, "turn-3");
        turn_is(&mut codex, "turn/completed", "turn-2", "completed");
        codex.named_turn = None;
        turn_is(&mut codex, "turn/started", "turn-3", "inProgress");
        assert_eq!(codex.turn(), Some("turn-3"));
        turn_is(&mut codex, "turn/completed", "turn-3", "completed");

        // Case 2: a second `turn/start` ACK overwrote `named_turn` before `"turn-3"` began.
        let mut codex = working(true);
        ended(&mut codex, "completed", json!([]));
        let first = send(&mut codex, "first", PromptMode::Send);
        turn_is(&mut codex, "turn/started", "turn-2", "inProgress");
        starts(&mut codex, &first, "turn-3");
        turn_is(&mut codex, "turn/completed", "turn-2", "completed");
        let second = send(&mut codex, "second", PromptMode::Send);
        turn_is(&mut codex, "turn/started", "turn-2b", "inProgress");
        starts(&mut codex, &second, "turn-4");
        turn_is(&mut codex, "turn/completed", "turn-2b", "completed");
        turn_is(&mut codex, "turn/started", "turn-3", "inProgress");
        assert_eq!(codex.turn(), Some("turn-3"));
        turn_is(&mut codex, "turn/completed", "turn-3", "completed");
        turn_is(&mut codex, "turn/started", "turn-4", "inProgress");
        assert_eq!(codex.turn(), Some("turn-4"));
    }

    /// A duplicate `turn/started` after `systemError` or `notLoaded` is still
    /// suppressed once the turn has already started.
    #[test]
    fn a_duplicate_turn_started_after_system_error_or_not_loaded_is_suppressed() {
        for status_type in ["systemError", "notLoaded"] {
            let mut codex = adapter();
            let req = send(&mut codex, "hello", PromptMode::Send);
            starts(&mut codex, &req, "turn-1");
            turn_is(&mut codex, "turn/started", "turn-1", "inProgress");
            assert_eq!(codex.turn(), Some("turn-1"));
            codex
                .receive(json!({
                    "method": "thread/status/changed",
                    "params": {"threadId": "thread-exact", "status": {"type": status_type}}
                }))
                .unwrap();
            assert!(codex.turn().is_none(), "{status_type}");
            let duplicate = codex
                .receive(json!({
                    "method": "turn/started",
                    "params": {
                        "threadId": "thread-exact",
                        "turn": {"id": "turn-1", "status": "inProgress", "items": []}
                    }
                }))
                .unwrap();
            assert!(duplicate.suppress_current_notification, "{status_type}");
            assert!(codex.turn().is_none(), "{status_type}");
        }
    }

    /// Its own turn can be over by the time Codex answers, and says then what
    /// became of it.
    #[test]
    fn a_late_answer_settles_a_message_by_how_its_own_turn_ended() {
        for (status, back) in [
            ("interrupted", vec!["next", MESSAGE_UNREAD]),
            ("completed", vec![]),
        ] {
            let mut codex = working(true);
            ended(&mut codex, "completed", json!([]));
            let next = send(&mut codex, "next", PromptMode::Send);
            for (turn, status) in [("turn-2", "interrupted"), ("turn-3", status)] {
                turn_is(&mut codex, "turn/started", turn, "inProgress");
                assert!(turn_is(&mut codex, "turn/completed", turn, status).is_empty());
            }
            assert_eq!(starts(&mut codex, &next, "turn-3"), back);
            assert!(codex.submissions.turn.taken.is_empty());
        }
    }

    /// No later turn says anything once the thread has closed.
    #[test]
    fn a_closed_thread_gives_back_a_message_of_another_turn() {
        for answered_first in [true, false] {
            let mut codex = working(true);
            ended(&mut codex, "completed", json!([]));
            let next = send(&mut codex, "next", PromptMode::Send);
            if answered_first {
                starts(&mut codex, &next, "turn-3");
            }
            turn_is(&mut codex, "turn/started", "turn-2", "inProgress");
            turn_is(&mut codex, "turn/completed", "turn-2", "interrupted");
            let mut told = texts(
                codex
                    .receive(json!({"method":"thread/closed","params":{"threadId":"thread-exact"}}))
                    .unwrap(),
            );
            if !answered_first {
                assert!(!told.contains(&"next".into()));
                told = starts(&mut codex, &next, "turn-3");
            }
            assert_eq!(told.iter().filter(|text| *text == "next").count(), 1);
            assert!(told.contains(&MESSAGE_UNCONFIRMED.into()));
        }
    }

    /// A hook can refuse what was steered into the turn ahead of it.
    #[test]
    fn a_refusal_is_not_put_down_to_a_message_of_another_turn() {
        let mut codex = adapter();
        let next = send(&mut codex, "next", PromptMode::Send);
        starts(&mut codex, &next, "turn-3");
        turn(&mut codex, "turn/started");
        send(&mut codex, "steered", PromptMode::Steer);
        assert_eq!(blocked(&mut codex).as_deref(), Some("steered"));
        assert!(ended(&mut codex, "interrupted", json!([])).is_empty());
        assert_eq!(
            turn_is(&mut codex, "turn/completed", "turn-3", "interrupted"),
            ["next", MESSAGE_UNCONFIRMED]
        );
    }

    fn courier(codex: &mut Codex) -> Value {
        codex
            .courier_steer(Command::Prompt {
                text: "from a peer".into(),
                attachments: Vec::new(),
                mode: PromptMode::Steer,
            })
            .unwrap()
            .writes
            .remove(0)
    }

    #[test]
    fn a_steer_a_stop_overtook_comes_back() {
        let back = ["and the docs", MESSAGE_UNREAD];
        let mut codex = working(true);
        let steer = send(&mut codex, "and the docs", PromptMode::Steer);
        assert!(answer(&mut codex, &steer).is_empty());
        assert_eq!(ended(&mut codex, "interrupted", json!([])), back);
        // Only once, and not with a later turn.
        assert_eq!(next_turn_stopped(&mut codex), ["next"]);

        // Codex's answer can come behind the end of the turn.
        let mut codex = working(true);
        let steer = send(&mut codex, "and the docs", PromptMode::Steer);
        assert!(ended(&mut codex, "interrupted", json!([])).is_empty());
        assert_eq!(answer(&mut codex, &steer), back);

        // One it refuses goes back to whoever sent it, by that answer.
        let mut codex = working(true);
        let steer = send(&mut codex, "and the docs", PromptMode::Steer);
        assert!(ended(&mut codex, "interrupted", json!([])).is_empty());
        let refused = codex
            .receive(json!({"id":steer["id"],"error":{"code":-32600,"message":"no turn"}}))
            .unwrap();
        assert!(matches!(
            refused.prompt_acknowledgement,
            Some(PromptAcknowledgement::Settled { result: Err(_), .. })
        ));
        assert!(texts(refused).is_empty());
    }

    /// The turn was under way when the chat was opened, and nothing announced
    /// it since.
    #[test]
    fn a_steer_into_a_turn_first_seen_in_the_history_comes_back() {
        for (status, back) in [
            ("interrupted", vec!["and the docs", MESSAGE_UNCONFIRMED]),
            ("completed", vec![]),
        ] {
            let mut codex = adapter();
            codex.observe_scalar_busy(true);
            codex.history_turn = Some("turn-1".into());
            let steer = send(&mut codex, "and the docs", PromptMode::Steer);
            assert_eq!(steer["method"], "turn/steer");
            answer(&mut codex, &steer);
            assert_eq!(ended(&mut codex, status, json!([])), back);
            assert!(codex.submissions.turn.taken.is_empty());
        }
    }

    #[test]
    fn a_message_whose_turn_is_stopped_before_codex_reads_it_comes_back() {
        // A slow hook or a compaction can hold a turn up before it reads what
        // started it.
        let mut codex = adapter();
        let first = send(&mut codex, "first", PromptMode::Send);
        turn(&mut codex, "turn/started");
        answer(&mut codex, &first);
        assert_eq!(
            ended(&mut codex, "interrupted", json!([])),
            ["first", MESSAGE_UNCONFIRMED]
        );

        // Codex names what it records, so this one it never read.
        let mut codex = working(true);
        ended(&mut codex, "completed", json!([]));
        let next = send(&mut codex, "next", PromptMode::Send);
        codex
            .receive(
                json!({"method":"turn/started","params":{"threadId":"thread-exact",
                "turn":{"id":"turn-2","status":"inProgress","items":[]}}}),
            )
            .unwrap();
        codex
            .receive(json!({"id":next["id"],"result":{
                "turn":{"id":"turn-2","status":"inProgress","items":[]}}}))
            .unwrap();
        let stopped = codex
            .receive(
                json!({"method":"turn/completed","params":{"threadId":"thread-exact",
                "turn":{"id":"turn-2","status":"interrupted","items":[]}}}),
            )
            .unwrap();
        assert_eq!(texts(stopped), ["next", MESSAGE_UNREAD]);
    }

    #[test]
    fn a_message_codex_recorded_without_its_name_does_not_come_back() {
        let mut codex = adapter();
        for mode in [PromptMode::Send, PromptMode::Steer, PromptMode::Steer] {
            let frame = send(&mut codex, "go on", mode);
            if mode == PromptMode::Send {
                turn(&mut codex, "turn/started");
            }
            answer(&mut codex, &frame);
        }
        // Codex reports each item twice, and stops before the third message.
        for id in ["u1", "u2"] {
            for method in ["item/started", "item/completed"] {
                codex
                    .receive(json!({"method":method,"params":{
                        "threadId":"thread-exact","turnId":"turn-1",
                        "item":{"type":"userMessage","id":id,"clientId":null,
                            "content":[{"type":"text","text":"go on"}]},
                    }}))
                    .unwrap();
            }
        }
        assert_eq!(
            ended(&mut codex, "interrupted", json!([])),
            ["go on", MESSAGE_UNCONFIRMED]
        );
    }

    /// Another client took the first message off the queue, and the turn is
    /// of the second.
    #[test]
    fn a_message_removed_from_the_queue_elsewhere_does_not_come_back() {
        let mut codex = adapter();
        list(&mut codex, json!([queued("one"), queued("two")]));
        list(&mut codex, json!([queued("two")]));
        turn(&mut codex, "turn/started");
        let item = json!({"type":"userMessage","id":"u1","clientId":"client-two",
            "content":[{"type":"text","text":"two"}]});
        assert_eq!(ended(&mut codex, "interrupted", json!([item])), ["two"]);
    }

    /// Codex's answer says what became of it, and gives the text back if it
    /// refused.
    #[test]
    fn a_closed_thread_waits_for_the_answer_to_a_message() {
        for refused in [true, false] {
            let mut codex = working(true);
            let steer = send(&mut codex, "and the docs", PromptMode::Steer);
            let closed = codex
                .receive(json!({"method":"thread/closed","params":{"threadId":"thread-exact"}}))
                .unwrap();
            assert!(!texts(closed).contains(&"and the docs".into()));
            let answered = if refused {
                texts(
                    codex
                        .receive(json!({"id":steer["id"],
                            "error":{"code":-32600,"message":"no turn"}}))
                        .unwrap(),
                )
            } else {
                answer(&mut codex, &steer)
            };
            assert_eq!(answered.contains(&"and the docs".into()), !refused);
        }
    }

    #[test]
    fn a_steer_codex_recorded_does_not_come_back() {
        let mut codex = working(true);
        let steer = send(&mut codex, "and the docs", PromptMode::Steer);
        answer(&mut codex, &steer);
        recorded(&mut codex, &steer);
        assert!(ended(&mut codex, "interrupted", json!([])).is_empty());

        // The stopped turn can be what names it.
        let mut codex = working(true);
        let steer = send(&mut codex, "and the docs", PromptMode::Steer);
        answer(&mut codex, &steer);
        let item = json!({"type":"userMessage","id":"u2",
            "clientId":steer["params"]["clientUserMessageId"],"content":steer["params"]["input"]});
        assert!(!ended(&mut codex, "interrupted", json!([item])).contains(&MESSAGE_UNREAD.into()));

        // A turn that ends by itself records what it was given.
        for status in ["completed", "failed"] {
            let mut codex = working(true);
            let steer = send(&mut codex, "and the docs", PromptMode::Steer);
            answer(&mut codex, &steer);
            assert!(!ended(&mut codex, status, json!([])).contains(&"and the docs".into()));
        }
    }

    #[test]
    fn a_steer_codex_may_have_read_is_not_called_unread() {
        // This Codex has named no message it recorded.
        let mut codex = working(false);
        codex.submissions.turn.taken.clear();
        let steer = send(&mut codex, "and the docs", PromptMode::Steer);
        answer(&mut codex, &steer);
        assert_eq!(
            ended(&mut codex, "interrupted", json!([])),
            ["and the docs", MESSAGE_UNCONFIRMED]
        );

        // A closed thread says nothing more.
        let mut codex = working(true);
        let steer = send(&mut codex, "and the docs", PromptMode::Steer);
        answer(&mut codex, &steer);
        let closed = codex
            .receive(json!({"method":"thread/closed","params":{"threadId":"thread-exact"}}))
            .unwrap();
        assert_eq!(texts(closed), ["and the docs", MESSAGE_UNCONFIRMED]);
    }

    #[test]
    fn a_blocked_steer_is_told_apart_from_one_a_stop_overtook() {
        let mut codex = working(true);
        for text in ["blocked", "unread"] {
            let steer = send(&mut codex, text, PromptMode::Steer);
            answer(&mut codex, &steer);
        }
        assert_eq!(blocked(&mut codex).as_deref(), Some("blocked"));
        assert_eq!(
            ended(&mut codex, "interrupted", json!([])),
            ["unread", MESSAGE_UNREAD]
        );
    }

    #[test]
    fn a_courier_hears_what_became_of_its_steer() {
        let mut codex = working(true);
        let steer = courier(&mut codex);
        answer(&mut codex, &steer);
        assert!(codex.courier_steer_pending());
        assert!(ended(&mut codex, "interrupted", json!([])).is_empty());
        assert!(!codex.courier_steer_pending());
        assert!(matches!(
            codex.take_courier_steer(),
            Some(Err(Rejection::Refused(_)))
        ));

        let mut codex = working(false);
        let steer = courier(&mut codex);
        answer(&mut codex, &steer);
        ended(&mut codex, "interrupted", json!([]));
        assert!(matches!(
            codex.take_courier_steer(),
            Some(Err(Rejection::Unacknowledged(_)))
        ));

        let mut codex = working(true);
        let steer = courier(&mut codex);
        answer(&mut codex, &steer);
        ended(&mut codex, "completed", json!([]));
        assert_eq!(codex.take_courier_steer(), Some(Ok(())));

        // Blocked by a hook, it isn't offered again.
        let mut codex = working(true);
        let steer = courier(&mut codex);
        answer(&mut codex, &steer);
        assert_eq!(blocked_courier(&mut codex), 1);
        assert!(!codex.courier_steer_pending());
        assert_eq!(codex.take_courier_steer(), Some(Ok(())));
    }

    fn blocked_courier(codex: &mut Codex) -> usize {
        started(codex);
        hook(codex, "userPromptSubmit", "blocked", json!([])).len()
    }

    fn queued(id: &str) -> Value {
        json!({"id":id,"clientUserMessageId":format!("client-{id}"),
            "input":[{"type":"text","text":id}]})
    }

    fn list(codex: &mut Codex, entries: Value) -> Vec<String> {
        let mut step = Step::default();
        codex
            .queue_page(&json!({"data":entries}), &mut step)
            .unwrap();
        texts(step)
    }

    fn texts(step: Step) -> Vec<String> {
        step.events
            .into_iter()
            .filter_map(|event| match event {
                Event::Item(Item {
                    content: ItemContent::Text { text, .. },
                    ..
                }) => Some(text),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_blocked_message_from_the_queue_is_shown() {
        // The listing without it can come before the turn or after it.
        for listed_first in [true, false] {
            let mut codex = adapter();
            list(&mut codex, json!([queued("one"), queued("two")]));
            if listed_first {
                list(&mut codex, json!([queued("two")]));
            }
            turn(&mut codex, "turn/started");
            if !listed_first {
                list(&mut codex, json!([queued("two")]));
            }
            send(&mut codex, "steered", PromptMode::Steer);
            assert_eq!(blocked(&mut codex).as_deref(), Some("one"));
            assert_eq!(blocked(&mut codex).as_deref(), Some("steered"));
            assert_eq!(blocked(&mut codex), None);
        }
    }

    /// Codex starts turns of its own, so a turn nothing was sent for need
    /// not have taken what heads the queue.
    #[test]
    fn a_refusal_waits_for_the_queue_to_say_whose_it_is() {
        for (left, expected) in [(json!([queued("one")]), "steered"), (json!([]), "one")] {
            for ended in [false, true] {
                let mut codex = adapter();
                codex.queue_available = true;
                list(&mut codex, json!([queued("one")]));
                turn(&mut codex, "turn/started");
                send(&mut codex, "steered", PromptMode::Steer);
                held(&mut codex);
                if ended {
                    codex.submissions.turn_ended(finished());
                }
                assert_eq!(
                    list(&mut codex, left.clone()),
                    [expected, "A hook blocked this message."]
                );
            }
        }
    }

    /// The first message refused may be one the queue would have named, so
    /// the one steered after it is not shown in its place.
    #[test]
    fn a_failed_listing_blames_no_message_it_cannot_name() {
        let mut codex = adapter();
        codex.queue_available = true;
        list(&mut codex, json!([queued("one")]));
        turn(&mut codex, "turn/started");
        send(&mut codex, "steered", PromptMode::Steer);
        let failed = |codex: &mut Codex| {
            let mut step = Step::default();
            codex.queue_unlisted(&mut step).unwrap();
            texts(step)
        };
        // One that fails before the refusal leaves it to ask again.
        assert!(failed(&mut codex).is_empty());
        started(&mut codex);
        assert!(hook(&mut codex, "userPromptSubmit", "blocked", json!([])).is_empty());
        assert_eq!(failed(&mut codex), ["A hook blocked this message."]);
        assert_eq!(blocked(&mut codex).as_deref(), Some("steered"));
    }

    /// The refusal of the running turn's message, before a listing answers.
    fn held(codex: &mut Codex) {
        codex.pending.clear();
        started(codex);
        assert!(hook(codex, "userPromptSubmit", "blocked", json!([])).is_empty());
    }

    #[test]
    fn refusals_of_turns_in_a_row_keep_their_messages() {
        const BLOCKED: &str = "A hook blocked this message.";
        // The queue's next message, with the listing after its turn started
        // or before.
        for started_first in [true, false] {
            let mut codex = adapter();
            codex.queue_available = true;
            list(&mut codex, json!([queued("one"), queued("two")]));
            codex.submissions.turn_started("turn-1");
            held(&mut codex);
            codex.submissions.turn_ended(finished());
            if started_first {
                codex.submissions.turn_started("turn-1");
                held(&mut codex);
                assert_eq!(
                    list(&mut codex, json!([])),
                    ["one", BLOCKED, "two", BLOCKED]
                );
            } else {
                assert_eq!(list(&mut codex, json!([])), ["one", BLOCKED]);
                codex.submissions.turn_started("turn-1");
                assert_eq!(blocked(&mut codex).as_deref(), Some("two"));
            }
        }
        // One sent once the turn had ended.
        let mut codex = adapter();
        codex.queue_available = true;
        list(&mut codex, json!([queued("one")]));
        codex.submissions.turn_started("turn-1");
        held(&mut codex);
        codex.submissions.turn_ended(finished());
        send(&mut codex, "sent", PromptMode::Send);
        codex.submissions.turn_started("turn-1");
        held(&mut codex);
        assert_eq!(
            list(&mut codex, json!([])),
            ["one", BLOCKED, "sent", BLOCKED]
        );
    }

    /// Codex starts turns of its own, and one can end before its message is
    /// recorded or refused.
    #[test]
    fn the_queue_is_shared_out_among_the_turns_that_may_have_used_it() {
        const BLOCKED: &str = "A hook blocked this message.";
        // A turn of Codex's own refused a steer; the next took the queue's.
        let mut codex = adapter();
        codex.queue_available = true;
        list(&mut codex, json!([queued("one")]));
        turn(&mut codex, "turn/started");
        send(&mut codex, "steered", PromptMode::Steer);
        held(&mut codex);
        codex.submissions.turn_ended(finished());
        codex.submissions.turn_started("turn-1");
        assert_eq!(list(&mut codex, json!([])), [BLOCKED]);
        assert_eq!(blocked(&mut codex).as_deref(), Some("one"));

        // One stopped while its message's hooks ran.
        let mut codex = adapter();
        codex.queue_available = true;
        list(&mut codex, json!([queued("one"), queued("two")]));
        codex.submissions.turn_started("turn-1");
        codex.submissions.turn_ended(finished());
        codex.submissions.turn_started("turn-1");
        list(&mut codex, json!([]));
        assert_eq!(blocked(&mut codex).as_deref(), Some("two"));
    }

    /// Codex starts the queue's head, and can refuse to start another.
    #[test]
    fn a_message_asked_to_start_is_not_taken_for_the_one_that_did() {
        let mut codex = adapter();
        codex.queue_available = true;
        list(&mut codex, json!([queued("one"), queued("two")]));
        let asked = codex
            .command(Command::StartQueued { id: "two".into() })
            .unwrap();
        codex
            .receive(json!({"id":asked.writes[0]["id"],
                "error":{"code":-32600,"message":"thread already has an active or pending turn"}}))
            .unwrap();
        turn(&mut codex, "turn/started");
        held(&mut codex);
        assert_eq!(
            list(&mut codex, json!([queued("two")])),
            ["one", "A hook blocked this message."]
        );
    }

    /// A refusal told without its message leaves that message in the last
    /// listing read, where it must not stand for the next turn's.
    #[test]
    fn a_message_refused_unnamed_is_not_taken_for_the_next() {
        let mut codex = adapter();
        codex.queue_available = true;
        list(&mut codex, json!([queued("one"), queued("two")]));
        codex.submissions.turn_started("turn-1");
        held(&mut codex);
        let mut step = Step::default();
        codex.queue_unlisted(&mut step).unwrap();
        assert_eq!(texts(step), ["A hook blocked this message."]);
        codex.submissions.turn_ended(finished());
        codex.submissions.turn_started("turn-1");
        list(&mut codex, json!([]));
        assert_eq!(blocked(&mut codex).as_deref(), Some("two"));
    }

    /// The queue is read as such a turn starts, so what leaves it later is
    /// not put down to that turn.
    #[test]
    fn a_turn_of_codexs_own_takes_nothing_from_the_queue() {
        let mut codex = adapter();
        codex.queue_available = true;
        list(&mut codex, json!([queued("one")]));
        let step = codex
            .receive(
                json!({"method":"turn/started","params":{"threadId":"thread-exact",
                "turn":{"id":"turn-1","status":"inProgress","items":[]}}}),
            )
            .unwrap();
        assert!(
            step.writes
                .iter()
                .any(|write| write["method"] == "thread/queue/list")
        );
        codex.pending.clear();
        list(&mut codex, json!([queued("one")]));
        codex.submissions.turn_ended(finished());
        list(&mut codex, json!([]));
        codex.submissions.turn_started("turn-1");
        assert_eq!(blocked(&mut codex).as_deref(), Some("one"));
    }

    /// A listing asked for before the turn may still hold what it took.
    #[test]
    fn a_listing_from_before_the_turn_does_not_settle_it() {
        let mut codex = adapter();
        codex.queue_available = true;
        list(&mut codex, json!([queued("one")]));
        codex.read_queue(&mut Step::default()).unwrap();
        turn(&mut codex, "turn/started");
        codex.pending.clear();
        assert!(list(&mut codex, json!([queued("one")])).is_empty());
        held(&mut codex);
        assert_eq!(
            list(&mut codex, json!([])),
            ["one", "A hook blocked this message."]
        );
    }

    #[test]
    fn a_thread_closing_still_says_what_was_refused() {
        let mut codex = adapter();
        codex.queue_available = true;
        list(&mut codex, json!([queued("one")]));
        turn(&mut codex, "turn/started");
        started(&mut codex);
        assert!(hook(&mut codex, "userPromptSubmit", "blocked", json!([])).is_empty());
        let closed = codex
            .receive(json!({"method":"thread/closed","params":{"threadId":"thread-exact"}}))
            .unwrap();
        assert!(texts(closed).contains(&"A hook blocked this message.".to_owned()));
    }

    #[test]
    fn only_a_refusal_leaves_a_row() {
        let mut codex = adapter();
        let warning = json!([{"kind":"warning","text":"checked"}]);
        for (event, status) in [
            ("preToolUse", "completed"),
            ("postToolUse", "blocked"),
            ("stop", "blocked"),
            ("preToolUse", "failed"),
        ] {
            assert!(hook(&mut codex, event, status, warning.clone()).is_empty());
        }
        assert_eq!(
            hook(&mut codex, "preToolUse", "blocked", warning),
            [(Role::System, "A hook blocked a tool call: checked".into())]
        );
    }
}
