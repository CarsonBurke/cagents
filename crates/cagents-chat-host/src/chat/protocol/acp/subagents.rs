//! Antigravity's subagents, as its parent session reports them.
//!
//! agy 1.5.17 starts one with an `invoke_subagent` tool call, whose input
//! names its `Role` and gives its `Prompt`, and which reports `completed` as
//! soon as the subagent has started. The subagent's own steps then arrive in
//! the parent session under the tool call ID `<child session ID>:<call ID>`,
//! including the steps that need approval. The stream may omit its reads,
//! messages and report to the parent. An observed live child tool can
//! outlast a parent prompt, and a stopped session fails those commands.
//!
//! Agy's saved invocation result can identify the child that it started.
//! Without it, a child can be matched by the tool evidence it reports or
//! by elimination. A child that cannot be matched is provisionally listed
//! under its own session ID. The entries can merge at turn end once more
//! evidence is available.
use super::subagent_records::Records;
use super::tool_item;
use super::tools::{self, CallEnd, Calls};
use crate::chat::{Event, ToolStatus};
use crate::notifications::Kind;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};

/// The child sessions whose steps are kept, plus any needed by open requests.
pub(super) const MAX_CHILDREN: usize = 16;
/// The `invoke_subagent` calls remembered, so a revision of one is not
/// taken for another subagent.
pub(super) const MAX_INVOCATIONS: usize = 128;
/// A prompt's opening is enough to say what the subagent was asked to do.
const MAX_PROMPT: usize = 16 * 1024;
/// Shorter text, such as `ls`, would name a prompt by chance.
const MIN_EVIDENCE: usize = 8;

/// The title agy gives an `invoke_subagent` call, which a revision of the
/// call may carry without its name.
const INVOKE_TITLE: &str = "Run invoke_subagent";

/// A subagent as its `invoke_subagent` call lists it.
struct Listing {
    subagent: String,
    role: String,
    prompt: String,
    model: Option<String>,
}

impl Listing {
    fn event(&self, status: ToolStatus) -> Event {
        Event::Subagent {
            id: self.subagent.clone(),
            kind: self.role.clone(),
            description: self.prompt.clone(),
            status: Some(status),
            background: Some(false),
            model: self.model.clone(),
            waiting: Some(false),
            detail: None,
        }
    }
}

struct Child {
    /// The subagent it is listed under: the call that started it, or its
    /// own session ID.
    subagent: String,
    calls: Calls,
}

struct Invocation {
    id: String,
    prompt: String,
    /// When the call began, within this turn.
    sequence: usize,
}

struct ProvisionalChild {
    id: String,
    /// Only calls already begun at the first child step can have started it.
    invocation_cutoff: usize,
}

impl ProvisionalChild {
    fn eligible(&self, call: &Invocation) -> bool {
        call.sequence < self.invocation_cutoff
    }
}

#[derive(Default)]
pub(super) struct Subagents {
    records: Option<Records>,
    /// Subagents started this turn that no child has been matched to, with
    /// their prompts, in the order they were started.
    unmatched: Vec<Invocation>,
    provisional: Vec<ProvisionalChild>,
    next_invocation: usize,
    /// The retention limit has hidden a potential match or competing child.
    incomplete: bool,
    /// The subagents attached to this turn. Detached work is observed
    /// independently through each child's calls.
    live: Vec<String>,
    /// This turn's calls still pending, such as one awaiting the reader's
    /// approval, whose subagents have not started.
    held: Vec<Listing>,
    /// Each with whether it has reported its subagent started.
    invocations: VecDeque<(String, bool)>,
    /// The role each remembered subagent was started under.
    roles: HashMap<String, String>,
    children: HashMap<String, Child>,
    order: VecDeque<String>,
    /// The subagents of children no longer kept, so that one heard from
    /// again stays with the subagent it was matched to.
    evicted: VecDeque<(String, String)>,
}

/// The child session a tool call ID names, where it is a subagent's.
pub(super) fn child_of(id: &str) -> Option<&str> {
    let (child, call) = id.split_once(':')?;
    (!call.is_empty() && uuid::Uuid::try_parse(child).is_ok()).then_some(child)
}

impl Subagents {
    pub fn new(records: Option<Records>) -> Self {
        Self {
            records,
            ..Self::default()
        }
    }

    /// Lists the subagent an `invoke_subagent` call starts, once the call is
    /// under way, and ends it if the call fails. A call still pending, as
    /// while it awaits approval, lists none yet. Replayed, it has ended.
    pub fn invoked(&mut self, update: &Value, live: bool) -> Option<Event> {
        let id = update["toolCallId"].as_str().filter(|id| !id.is_empty())?;
        let status = update["status"].as_str();
        let failed = status == Some("failed");
        let begun = matches!(status, Some("in_progress" | "completed"));
        if let Some((_, started)) = self.invocations.iter_mut().find(|(known, _)| known == id) {
            // A call that reported its subagent started cannot take that
            // back: a later failure, delivered out of order, says less.
            if *started {
                return None;
            }
            *started = status == Some("completed");
            return if failed {
                self.unstarted(id, ToolStatus::Failed)
            } else if begun {
                self.begin_held(id)
            } else {
                None
            };
        }
        if update["name"].as_str() != Some("invoke_subagent")
            && update["title"].as_str() != Some(INVOKE_TITLE)
        {
            return None;
        }
        if self.invocations.len() == MAX_INVOCATIONS
            && let Some((oldest, _)) = self.invocations.pop_front()
        {
            let oldest = listed(&oldest);
            self.roles.remove(&oldest);
            self.held.retain(|held| held.subagent != oldest);
        }
        self.invocations
            .push_back((id.to_owned(), status == Some("completed")));
        // The step shows `rawInput`, and so does the step that links to it.
        let input = &update["rawInput"];
        let text = |field: &str| input[field].as_str().map(str::trim).unwrap_or_default();
        let listing = Listing {
            subagent: listed(id),
            role: bounded(text("Role")),
            prompt: bounded(text("Prompt")),
            model: Some(text("Model"))
                .filter(|model| !model.is_empty() && *model != "inherit")
                .map(str::to_owned),
        };
        self.roles
            .insert(listing.subagent.clone(), listing.role.clone());
        if failed {
            Some(listing.event(ToolStatus::Failed))
        } else if !live {
            Some(listing.event(ToolStatus::Ended))
        } else if begun {
            Some(self.begin(listing))
        } else {
            // Still pending, the call may yet be refused: its subagent is
            // listed once it starts.
            if self.held.len() == MAX_INVOCATIONS {
                self.held.remove(0);
            }
            self.held.push(listing);
            None
        }
    }

    /// Lists a subagent of this turn as started, where children may be
    /// matched to it.
    fn begin(&mut self, listing: Listing) -> Event {
        if self.unmatched.len() == MAX_INVOCATIONS {
            self.unmatched.remove(0);
            // Retention dropping a call is no evidence of who started a child.
            self.incomplete = true;
        }
        self.unmatched.push(Invocation {
            id: listing.subagent.clone(),
            prompt: listing.prompt.clone(),
            sequence: self.next_invocation,
        });
        self.next_invocation += 1;
        self.keep_live(listing.subagent.clone());
        listing.event(ToolStatus::Running)
    }

    /// Starts the subagent of the pending call `id`, if it is held.
    fn begin_held(&mut self, id: &str) -> Option<Event> {
        let subagent = listed(id);
        let index = self
            .held
            .iter()
            .position(|held| held.subagent == subagent)?;
        let listing = self.held.remove(index);
        Some(self.begin(listing))
    }

    fn keep_live(&mut self, subagent: String) {
        if self.live.len() == MAX_INVOCATIONS {
            self.live.remove(0);
        }
        self.live.push(subagent);
    }

    /// Shows a subagent's step in its own transcript. `None` when `update`
    /// is one of the parent's own.
    pub fn step(
        &mut self,
        observe_start: bool,
        update: &Value,
        live: bool,
        session: Option<&str>,
        questions: Option<(&super::antigravity_records::Records, &str)>,
    ) -> Option<Vec<Event>> {
        let id = update["toolCallId"].as_str()?;
        let child = child_of(id)?.to_owned();
        let mut events = Vec::new();
        let mut new_row = false;
        if !self.children.contains_key(&child) {
            let known = self
                .evicted
                .iter()
                .position(|(evicted, _)| *evicted == child)
                .and_then(|index| self.evicted.remove(index))
                .map(|(_, subagent)| subagent);
            let new = known.is_none();
            let recorded = if new && !self.invocations.is_empty() {
                self.recorded_invocation(session, &child)
            } else {
                None
            };
            let prior = recorded
                .as_deref()
                .is_some_and(|id| self.started_invocation(id) && !self.is_live(id));
            let live = live && !prior;
            if new && live {
                // A new child shows that the calls still pending started.
                for listing in std::mem::take(&mut self.held) {
                    events.push(self.begin(listing));
                }
            }
            let subagent = known
                .or_else(|| self.match_child(recorded, update, live))
                .unwrap_or_else(|| child.clone());
            if new && subagent == child {
                new_row = true;
                if live {
                    self.keep_live(child.clone());
                    if self.provisional.len() == MAX_CHILDREN {
                        self.incomplete = true;
                    } else {
                        self.provisional.push(ProvisionalChild {
                            id: child.clone(),
                            invocation_cutoff: self.next_invocation,
                        });
                    }
                }
            }
            while self.order.len() >= MAX_CHILDREN {
                let mut candidates = self
                    .order
                    .iter()
                    .enumerate()
                    .filter(|(_, id)| !self.children[*id].calls.has_requests());
                let Some((index, _)) = candidates
                    .clone()
                    .find(|(_, id)| !self.children[*id].calls.has_confirmed_work())
                    .or_else(|| candidates.next())
                else {
                    break;
                };
                let oldest = self.order.remove(index).unwrap();
                let mut gone = self.children.remove(&oldest).unwrap();
                if !self.is_live(&gone.subagent) && gone.calls.has_confirmed_work() {
                    // The old row may outlive our correlation cache. End
                    // its observed activity when we forget its tool IDs.
                    events.extend(gone.settle_steps(CallEnd::Forgotten));
                    events.push(detached(gone.subagent.clone(), ToolStatus::Ended, false));
                }
                self.incomplete |= self.provisional.iter().any(|child| child.id == oldest);
                if self.evicted.len() == MAX_INVOCATIONS {
                    self.evicted.pop_front();
                }
                self.evicted.push_back((oldest, gone.subagent));
            }
            self.order.push_back(child.clone());
            self.children.insert(
                child.clone(),
                Child {
                    subagent,
                    calls: Calls::default(),
                },
            );
        }
        let attached = self.is_live(&self.children.get(&child)?.subagent);
        let known = self.children.get_mut(&child)?;
        let was_working = !attached && known.calls.has_confirmed_work();
        let item = known.calls.merge(observe_start, update, questions);
        let working = !attached && known.calls.has_confirmed_work();
        if new_row {
            events.push(Event::Subagent {
                id: known.subagent.clone(),
                kind: String::new(),
                description: String::new(),
                status: Some(if attached || working {
                    ToolStatus::Running
                } else {
                    ToolStatus::Ended
                }),
                background: Some(working),
                model: None,
                waiting: Some(false),
                detail: None,
            });
        }
        if let Some((item, content)) = item {
            events.push(Event::SubagentItem {
                id: known.subagent.clone(),
                item: tool_item(item, content),
            });
        }
        if !new_row && working != was_working && !known.calls.has_requests() {
            events.push(detached(
                known.subagent.clone(),
                if working {
                    ToolStatus::Running
                } else {
                    ToolStatus::Ended
                },
                false,
            ));
        }
        Some(events)
    }

    fn recorded_invocation(&self, session: Option<&str>, child: &str) -> Option<String> {
        let call = self.records.as_ref()?.invocation(session?, child)?;
        Some(listed(&call))
    }

    fn started_invocation(&self, id: &str) -> bool {
        self.invocations
            .iter()
            .any(|(call, started)| *started && id.strip_prefix("tool:") == Some(call.as_str()))
    }

    fn match_child(
        &mut self,
        recorded: Option<String>,
        update: &Value,
        live: bool,
    ) -> Option<String> {
        if let Some(id) = recorded {
            if let Some(index) = self.unmatched.iter().position(|call| call.id == id) {
                return Some(self.unmatched.remove(index).id);
            }
            // A child's first step may arrive after its invocation's turn.
            // Only a saved result can tie it to one of those earlier calls.
            let assigned = self.children.values().any(|child| child.subagent == id)
                || self.evicted.iter().any(|(_, subagent)| *subagent == id);
            return (self.started_invocation(&id) && !assigned).then_some(id);
        }
        if live { self.matched(update) } else { None }
    }

    /// The call that started this child, when the evidence names one.
    fn matched(&mut self, update: &Value) -> Option<String> {
        if self.incomplete {
            return None;
        }
        let index = match self.unmatched.as_slice() {
            [] => None,
            [call] if !self.provisional.iter().any(|child| child.eligible(call)) => Some(0),
            _ => {
                let evidence = tools::evidence(update);
                let mut named = self
                    .unmatched
                    .iter()
                    .enumerate()
                    .filter(|(_, call)| evidence.iter().any(|text| names(&call.prompt, text)));
                match (named.next(), named.next()) {
                    (Some((index, call)), None)
                        if !self.would_displace(call, self.provisional.iter())
                            && !self.provisional.iter().any(|child| {
                                child.eligible(call)
                                    && self.evidence(child).is_none_or(|mut evidence| {
                                        evidence.any(|text| names(&call.prompt, &text))
                                    })
                            }) =>
                    {
                        Some(index)
                    }
                    _ => None,
                }
            }
        };
        index.map(|index| self.unmatched.remove(index).id)
    }

    fn evidence(&self, child: &ProvisionalChild) -> Option<impl Iterator<Item = String> + '_> {
        self.children.get(&child.id)?.calls.evidence()
    }

    fn is_unmatched_child(&self, child: &ProvisionalChild) -> bool {
        self.children
            .get(&child.id)
            .is_some_and(|entry| entry.subagent == child.id)
    }

    /// Children are in first-step order, so their eligible invocations are
    /// nested prefixes. Do not take a call if a prefix would then have fewer
    /// calls left than the children which can only use that prefix.
    fn would_displace<'a>(
        &self,
        call: &Invocation,
        waiting: impl Iterator<Item = &'a ProvisionalChild>,
    ) -> bool {
        let Some(oldest) = self.unmatched.first() else {
            return false;
        };
        waiting
            .filter(|child| child.eligible(oldest) && self.is_unmatched_child(child))
            .enumerate()
            .any(|(index, child)| {
                child.eligible(call)
                    && self.unmatched.partition_point(|call| child.eligible(call)) <= index + 1
            })
    }

    /// Waiting until settlement keeps the child's live approval identity
    /// stable and gives other provisional children time to report evidence.
    fn reconcile(&mut self, session: Option<&str>, events: &mut Vec<Event>) {
        let mut provisional = std::mem::take(&mut self.provisional);
        // agy may have saved the invocation after the child first asked for
        // approval. Wait until the request is settled before moving its row.
        if !self.unmatched.is_empty() {
            provisional.retain(|child| {
                let Some(id) = self.recorded_invocation(session, &child.id) else {
                    return true;
                };
                if let Some(index) = self.unmatched.iter().position(|call| call.id == id) {
                    events.extend(self.merge_child(&child.id, index));
                }
                false
            });
        }
        if self.incomplete {
            return;
        }
        let mut candidates = Vec::with_capacity(provisional.len());
        let mut mentions = HashMap::<usize, usize>::new();
        for child in provisional {
            if !self.unmatched.iter().any(|call| child.eligible(call)) {
                continue;
            }
            let Some(evidence) = self.evidence(&child) else {
                return;
            };
            let mut named = HashSet::new();
            for text in evidence {
                for call in &self.unmatched {
                    if child.eligible(call) && names(&call.prompt, &text) {
                        named.insert(call.sequence);
                    }
                }
            }
            for sequence in &named {
                *mentions.entry(*sequence).or_default() += 1;
            }
            candidates.push((child, named));
        }
        for (child, named) in &candidates {
            let Some(sequence) = named
                .iter()
                .next()
                .filter(|sequence| named.len() == 1 && mentions[sequence] == 1)
            else {
                continue;
            };
            let Some(index) = self
                .unmatched
                .iter()
                .position(|call| call.sequence == *sequence)
            else {
                continue;
            };
            let waiting = candidates.iter().map(|(other, _)| other).filter(|other| {
                other.id != child.id && other.invocation_cutoff <= child.invocation_cutoff
            });
            if !self.would_displace(&self.unmatched[index], waiting) {
                events.extend(self.merge_child(&child.id, index));
            }
        }
        candidates.retain(|(child, _)| self.is_unmatched_child(child));

        if let [(child, named)] = candidates.as_slice()
            && named.is_empty()
        {
            let mut eligible = self
                .unmatched
                .iter()
                .enumerate()
                .filter(|(_, call)| child.eligible(call));
            if let (Some((index, _)), None) = (eligible.next(), eligible.next()) {
                events.extend(self.merge_child(&child.id, index));
            }
        }
    }

    fn merge_child(&mut self, id: &str, index: usize) -> Option<Event> {
        let target = &self.unmatched[index].id;
        self.children.get_mut(id)?.subagent.clone_from(target);
        self.live.retain(|live| live.as_str() != id);
        Some(Event::SubagentMerged {
            from: id.to_owned(),
            into: self.unmatched.remove(index).id,
        })
    }

    /// The subagent that made the call `id`, if a subagent made it.
    pub fn owner(&self, id: &str) -> Option<&str> {
        let child = self.children.get(child_of(id)?)?;
        Some(&child.subagent)
    }

    /// The subagent's calls that `id` is one of.
    pub fn calls(&self, id: &str) -> Option<&Calls> {
        Some(&self.children.get(child_of(id)?)?.calls)
    }

    pub fn request_open(&mut self, id: &str, open: bool) {
        if let Some(child) = child_of(id).and_then(|id| self.children.get_mut(id)) {
            child.calls.waiting(id, open);
        }
    }

    pub fn request_released(&self, id: String, background: bool) -> Event {
        if background
            && self
                .children
                .values()
                .any(|child| child.subagent == id && child.calls.has_confirmed_work())
        {
            return detached(id, ToolStatus::Running, false);
        }
        waiting(id, false, background)
    }

    pub fn reopen_request(&mut self, id: &str) -> Option<Event> {
        let child = self.children.get_mut(child_of(id)?)?;
        let (item, content) = child.calls.reopen_request(id)?;
        Some(Event::SubagentItem {
            id: child.subagent.clone(),
            item: tool_item(item, content),
        })
    }

    pub fn settle_request(&mut self, id: &str, status: ToolStatus) -> Option<Event> {
        let child = self.children.get_mut(child_of(id)?)?;
        let (item, content) = child.calls.settle_request(id, status)?;
        Some(Event::SubagentItem {
            id: child.subagent.clone(),
            item: tool_item(item, content),
        })
    }

    /// Keeps `record`, what became of the questions the subagent's call
    /// `id` asked, as that call's output; nothing when the call is not a
    /// subagent's, or already has an output.
    pub fn answered(
        &mut self,
        id: &str,
        record: String,
        questions: Option<(&super::antigravity_records::Records, &str)>,
    ) -> Option<Event> {
        let child = self.children.get_mut(child_of(id)?)?;
        let (item, content) = child.calls.answered(id, record, questions)?;
        Some(Event::SubagentItem {
            id: child.subagent.clone(),
            item: tool_item(item, content),
        })
    }

    /// Notes that the reader refused the subagent's call `id`; `false` when
    /// it is not a subagent's.
    pub fn declined(&mut self, id: &str) -> bool {
        let Some(child) = child_of(id).and_then(|child| self.children.get_mut(child)) else {
            return false;
        };
        child.calls.declined(id);
        true
    }

    /// What the subagent listed as `subagent` is called: the role it was
    /// started under, if it is known.
    pub fn name(&self, subagent: &str) -> &str {
        self.roles
            .get(subagent)
            .map(String::as_str)
            .filter(|role| !role.is_empty())
            .unwrap_or("Subagent")
    }

    /// Settles attached work when the parent replies. A child with a live
    /// tool becomes detached, and a session Stop stops detached calls too.
    pub fn settle(
        &mut self,
        outcome: Kind,
        session: Option<&str>,
        stop_background: bool,
    ) -> Vec<Event> {
        let mut events = Vec::new();
        self.reconcile(session, &mut events);
        let stopped = stop_background || outcome == Kind::Cancelled;
        for child in self.children.values_mut() {
            let attached = self.live.contains(&child.subagent);
            if !attached && !stop_background {
                continue;
            }
            let working = child.calls.has_confirmed_work();
            let waiting = child.calls.has_requests();
            if attached && (working || waiting) && !stopped {
                self.live.retain(|id| id != &child.subagent);
                events.push(detached(
                    child.subagent.clone(),
                    ToolStatus::Running,
                    waiting,
                ));
            } else {
                let end = if stopped {
                    CallEnd::Stopped
                } else {
                    CallEnd::ParentReplied
                };
                events.extend(child.settle_steps(end));
                if stop_background && !attached && working {
                    events.push(detached(child.subagent.clone(), ToolStatus::Stopped, false));
                }
            }
        }
        let status = match outcome {
            Kind::Succeeded => ToolStatus::Succeeded,
            Kind::Cancelled => ToolStatus::Stopped,
            _ => ToolStatus::Ended,
        };
        for id in std::mem::take(&mut self.live) {
            events.push(Event::Subagent {
                id,
                kind: String::new(),
                description: String::new(),
                status: Some(status),
                background: None,
                model: None,
                waiting: Some(false),
                detail: None,
            });
        }
        self.unmatched.clear();
        self.provisional.clear();
        self.next_invocation = 0;
        self.incomplete = false;
        self.held.clear();
        events
    }

    /// Ends, as `status`, the subagent the `invoke_subagent` call `id` was
    /// to start, when the call failed or will not run: no child can be its.
    pub fn unstarted(&mut self, id: &str, status: ToolStatus) -> Option<Event> {
        let subagent = listed(id);
        if let Some(index) = self.held.iter().position(|held| held.subagent == subagent) {
            return Some(self.held.remove(index).event(status));
        }
        let index = self.live.iter().position(|live| *live == subagent)?;
        self.live.remove(index);
        self.unmatched.retain(|call| call.id != subagent);
        Some(Event::Subagent {
            id: subagent,
            kind: String::new(),
            description: String::new(),
            status: Some(status),
            background: None,
            model: None,
            waiting: Some(false),
            detail: None,
        })
    }

    /// Whether `subagent` is one of this turn's.
    pub fn is_live(&self, subagent: &str) -> bool {
        self.live.iter().any(|live| live == subagent)
    }

    /// Whether a subagent of this turn is still at work.
    pub fn working(&self) -> bool {
        !self.live.is_empty()
    }
}

impl Child {
    fn settle_steps(&mut self, end: CallEnd) -> impl Iterator<Item = Event> {
        self.calls
            .settle_running(end)
            .into_iter()
            .map(|(item, content)| Event::SubagentItem {
                id: self.subagent.clone(),
                item: tool_item(item, content),
            })
    }
}

fn names(prompt: &str, text: &str) -> bool {
    text.len() >= MIN_EVIDENCE && prompt.contains(text)
}

/// The ID the subagent the call `id` started is listed under: the ID of the
/// call's step, so that the step links to it.
fn listed(id: &str) -> String {
    format!("tool:{id}")
}

/// Whether the subagent `id` waits for the reader's answer.
pub(super) fn waiting(id: String, waiting: bool, background: bool) -> Event {
    Event::Subagent {
        id,
        kind: String::new(),
        description: String::new(),
        // A request can be the only evidence of activity in a detached
        // child. With no observed work after it is cleared, end the row.
        status: background.then_some(if waiting {
            ToolStatus::Running
        } else {
            ToolStatus::Ended
        }),
        background: background.then_some(true),
        model: None,
        waiting: Some(waiting),
        detail: None,
    }
}

fn detached(id: String, status: ToolStatus, waiting: bool) -> Event {
    Event::Subagent {
        id,
        kind: String::new(),
        description: String::new(),
        status: Some(status),
        background: Some(true),
        model: None,
        waiting: Some(waiting),
        detail: None,
    }
}

fn bounded(text: &str) -> String {
    let mut end = text.len().min(MAX_PROMPT);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}
