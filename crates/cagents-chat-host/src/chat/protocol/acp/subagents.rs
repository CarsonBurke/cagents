//! Antigravity's subagents, as its parent session reports them.
//!
//! agy 1.5.17 starts one with an `invoke_subagent` tool call, whose input
//! names its `Role` and gives its `Prompt`, and which reports `completed` as
//! soon as the subagent has started. The subagent's own steps then arrive in
//! the parent session under the tool call ID `<child session ID>:<call ID>`,
//! including the steps that need approval. The stream may omit its reads,
//! messages and report to the parent, so the subagent's own conversation is
//! read for those ([`super::child_steps`]). An observed live child tool can
//! outlast a parent prompt, and a stopped session fails those commands.
//!
//! Agy's saved invocation result can identify the child that it started.
//! Without it, a child can be matched by the tool evidence it reports or
//! by elimination. A child that cannot be matched is provisionally listed
//! under its own session ID. The entries can merge at turn end once more
//! evidence is available.
//!
//! The stream never says when a subagent finishes: agy 1.6 reports back to
//! the parent outside ACP. A parent steered for hours would show every
//! subagent it started as working. So while the turn lasts, each subagent's
//! own conversation is looked at, and one whose steps have come to rest is
//! listed as finished; one that takes up work again is listed working.
use super::child_steps::{News, Reading, Shown};
use super::subagent_records::{ChildState, Records, Stamp};
use super::tool_item;
use super::tools::{self, CallEnd, Calls};
use crate::chat::{Event, Item, ItemContent, Phase, Role, ToolStatus, antigravity_tool};
use crate::notifications::Kind;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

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

/// How often a working subagent's conversation is looked at. A finish is
/// listed once two looks agree, so within twice this. Once none is
/// working, nothing is looked at until the parent or a child acts.
pub(super) const LOOK_INTERVAL: Duration = Duration::from_secs(2);
/// How many reads of [`super::subagent_records::SCAN_STEPS`] of the parent's
/// steps one look may take to catch up with a long conversation.
const SCANS_PER_LOOK: usize = 8;
/// The spawns of one turn remembered for calls the stream has yet to show.
const MAX_SPAWNED: usize = 1024;
/// How many further looks read a finished subagent the parent stirred,
/// while its conversation is missing or busy, before it is left as it was.
const REVISITS: u8 = 4;
/// The newest subagents of a reopened conversation whose steps are read: as
/// many as keep a transcript.
const REOPENED: usize = 32;
/// How many reads of [`super::subagent_records::SCAN_STEPS`] of a reopened
/// conversation's latest steps look for those.
const REOPENED_SCANS: i64 = 32;
/// What closes the transcript of a subagent whose own conversation could not
/// be read, which the stream told only some of.
pub(super) const STEPS_MISSING: &str =
    "Antigravity told cagents only some of this subagent's steps.";
/// The row that says so.
const MISSING_ID: &str = "antigravity-steps-missing";
/// How many looks a subagent watched after its turn may go without its
/// conversation changing, or while it is missing, before it is listed
/// ended: half an hour. One whose step stays live because agy lost it would
/// otherwise hold the conversation's work, and be read, for good.
pub(super) const BACKGROUND_QUIET_LOOKS: u32 = 900;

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

/// What agy's records last showed of one of this turn's subagents.
#[derive(Default)]
struct Watch {
    /// Its conversation, once known.
    child: Option<String>,
    /// How many more looks read it again though it finished: a read after
    /// the parent acted found its conversation missing or busy, as while agy
    /// writes it. Bounded, so a conversation gone for good is let go.
    revisits: u8,
    stamp: Option<Stamp>,
    state: Option<ChildState>,
    /// The step at which it was listed finished.
    finished: Option<i64>,
    /// Looks in a row, after its turn, that found its conversation unchanged
    /// or missing.
    quiet: u32,
    /// How far its steps have been shown.
    steps: Reading,
    /// Looks that could not read its steps since it came to rest.
    misses: u8,
    /// Its conversation has changed and could not be read since.
    behind: bool,
    /// Its transcript says that steps are missing.
    noted: bool,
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
    /// Each has a conversation of its own, of which the stream tells a part.
    told_in_part: bool,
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
    /// What the records show of this turn's subagents, by listed ID.
    watch: HashMap<String, Watch>,
    /// The parent's latest step before the spawns not yet read.
    spawn_cursor: Option<i64>,
    parent_stamp: Option<Stamp>,
    next_look: Option<Instant>,
    /// Whether the next look also reads the finished subagents, which only
    /// their parent's work or their own can start again.
    recheck: bool,
    /// Subagents of earlier turns their records showed still at work as
    /// their turn ended, watched until they finish.
    background: Vec<String>,
    /// This turn's spawns read from the parent's conversation, by listed
    /// ID: the step that started each and, once named, its child. A call
    /// can reach the stream after its spawn was read.
    spawned: HashMap<String, (i64, Option<String>)>,
    /// Subagents watched after their turn that their conversations showed
    /// finished, latest last, so that a streamed tool ending afterwards does
    /// not list one ended over how it finished.
    settled: VecDeque<String>,
    /// Muse subagent aliases (`subagent_id` / `agent_path`) mapped to the
    /// listed subagent ID (`tool:<call_id>`) from `subagent_spawn` output.
    muse_aliases: HashMap<String, String>,
    muse_alias_order: VecDeque<String>,
}

/// The child session a tool call ID names, where it is a subagent's.
pub(super) fn child_of(id: &str) -> Option<&str> {
    let (child, call) = id.split_once(':')?;
    (!call.is_empty() && uuid::Uuid::try_parse(child).is_ok()).then_some(child)
}

impl Subagents {
    pub fn new(records: Option<Records>, told_in_part: bool) -> Self {
        Self {
            records,
            told_in_part,
            ..Self::default()
        }
    }

    /// When the conversation `id` was last at work, where its records say.
    pub fn last_active(&self, id: &str) -> Option<u64> {
        self.records.as_ref()?.last_active(id)
    }

    /// Lists the subagent an `invoke_subagent` call starts, once the call is
    /// under way, and takes it off if the call fails, which started none. A
    /// call still pending, as while it awaits approval, lists none yet.
    /// Replayed, it has ended.
    pub fn invoked(&mut self, update: &Value, live: bool) -> Vec<Event> {
        let mut events = Vec::new();
        let Some(id) = update["toolCallId"].as_str().filter(|id| !id.is_empty()) else {
            return events;
        };
        let status = update["status"].as_str();
        let failed = status == Some("failed");
        let begun = matches!(status, Some("in_progress" | "completed"));
        if let Some(index) = self.invocations.iter().position(|(known, _)| known == id) {
            self.record_muse_aliases(id, update);
            // A call that reported its subagent started cannot take that
            // back: a later failure, delivered out of order, says less.
            if self.invocations[index].1 {
                return events;
            }
            self.invocations[index].1 = status == Some("completed");
            if failed {
                events.extend(self.unstarted(id, ToolStatus::Failed));
            } else if begun {
                self.begin_held(id, &mut events);
            }
            return events;
        }
        let name = update["name"].as_str().unwrap_or_default();
        let title = update["title"].as_str().unwrap_or_default();
        if name == "subagent_cancel" && status == Some("completed") {
            let input = &update["rawInput"];
            let target = input["subagent_id"]
                .as_str()
                .or_else(|| input["agent_path"].as_str())
                .map(str::trim)
                .filter(|target| !target.is_empty());
            if let Some(target) = target
                && let Some(subagent) = self.listed_as(target).map(str::to_owned)
                && self.is_live(&subagent)
            {
                self.live.retain(|live| live != &subagent);
                events.push(ended(subagent, ToolStatus::Stopped));
            }
            return events;
        }
        let is_antigravity = name == "invoke_subagent" || title == INVOKE_TITLE;
        let is_muse =
            name == "subagent_spawn" || title == "Run subagent_spawn" || title == "subagent_spawn";
        if !is_antigravity && !is_muse {
            return events;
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
        self.record_muse_aliases(id, update);
        // The step shows `rawInput`, and so does the step that links to it.
        let input = &update["rawInput"];
        let text = |field: &str| input[field].as_str().map(str::trim).unwrap_or_default();
        let listing = if is_muse {
            let role = ["subagent_type", "task_name", "name"]
                .into_iter()
                .map(text)
                .find(|value| !value.is_empty())
                .unwrap_or_default();
            let prompt = ["objective", "prompt", "description"]
                .into_iter()
                .map(text)
                .find(|value| !value.is_empty())
                .unwrap_or_default();
            Listing {
                subagent: listed(id),
                role: bounded(role),
                prompt: bounded(prompt),
                model: Some(text("model"))
                    .filter(|model| !model.is_empty() && *model != "inherit")
                    .map(str::to_owned),
            }
        } else {
            Listing {
                subagent: listed(id),
                role: bounded(text("Role")),
                prompt: bounded(text("Prompt")),
                model: Some(text("Model"))
                    .filter(|model| !model.is_empty() && *model != "inherit")
                    .map(str::to_owned),
            }
        };
        self.roles
            .insert(listing.subagent.clone(), listing.role.clone());
        // A call that failed started no subagent to list.
        if failed {
            return events;
        }
        if !live {
            events.push(listing.event(ToolStatus::Ended));
        } else if begun {
            self.begin(listing, &mut events);
        } else {
            // Still pending, the call may yet be refused: its subagent is
            // listed once it starts.
            if self.held.len() == MAX_INVOCATIONS {
                self.held.remove(0);
            }
            self.held.push(listing);
        }
        events
    }

    /// Lists a subagent of this turn as started, where children may be
    /// matched to it.
    fn begin(&mut self, listing: Listing, events: &mut Vec<Event>) {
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
        events.extend(self.keep_live(listing.subagent.clone()));
        events.push(listing.event(ToolStatus::Running));
    }

    /// Starts the subagent of the pending call `id`, if it is held.
    fn begin_held(&mut self, id: &str, events: &mut Vec<Event>) {
        let subagent = listed(id);
        if let Some(index) = self.held.iter().position(|held| held.subagent == subagent) {
            let listing = self.held.remove(index);
            self.begin(listing, events);
        }
    }

    /// Attaches `subagent` to this turn. Past the limit the oldest is let
    /// go, and ended unless it has already finished.
    fn keep_live(&mut self, subagent: String) -> Option<Event> {
        let dropped = (self.live.len() == MAX_INVOCATIONS).then(|| self.live.remove(0));
        if self.records.is_some() {
            self.watch.entry(subagent.clone()).or_default();
            self.next_look
                .get_or_insert_with(|| Instant::now() + LOOK_INTERVAL);
        }
        self.live.push(subagent);
        let dropped = dropped?;
        let finished = self
            .watch
            .remove(&dropped)
            .is_some_and(|watch| watch.finished.is_some());
        (!finished).then(|| ended(dropped, ToolStatus::Ended))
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
            let recorded = self.muse_aliases.get(&child).cloned().or_else(|| {
                if new && !self.invocations.is_empty() {
                    self.spawned_as(&child)
                        .or_else(|| self.recorded_invocation(session, &child))
                } else {
                    None
                }
            });
            let prior = recorded
                .as_deref()
                .is_some_and(|id| self.started_invocation(id) && !self.is_live(id));
            let live = live && !prior;
            if new && live {
                // A new child shows that the calls still pending started.
                for listing in std::mem::take(&mut self.held) {
                    self.begin(listing, &mut events);
                }
            }
            let subagent = known
                .or_else(|| self.match_child(recorded, update, live))
                .unwrap_or_else(|| child.clone());
            if new && subagent == child {
                new_row = true;
                if live {
                    events.extend(self.keep_live(child.clone()));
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
        let subagent = self.children.get(&child)?.subagent.clone();
        let attached = self.is_live(&subagent);
        if self.finished(&subagent) {
            // A finished subagent at work again.
            self.stir();
        }
        let known = self.children.get_mut(&child)?;
        let was_working = !attached && known.calls.has_confirmed_work();
        let item = known.calls.merge(observe_start, update, questions);
        let working = !attached && known.calls.has_confirmed_work();
        let known = &self.children[&child];
        let item = item.map(|(item, mut content)| {
            self.address(session, &mut content);
            (item, content)
        });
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
        // What its conversation showed of a call that has ended is all of it.
        let told = |item: &str| {
            let call = item.strip_prefix("tool:").unwrap_or(item);
            self.watch
                .get(&known.subagent)
                .is_some_and(|watch| watch.steps.has_ended(call))
        };
        if let Some((item, content)) = item.filter(|(item, _)| !told(item)) {
            events.push(Event::SubagentItem {
                id: known.subagent.clone(),
                item: tool_item(item, content),
            });
        }
        // A child watched in the background has ended only when its
        // conversation shows it: a streamed tool can finish mid-work, or
        // after the conversation showed how it finished. New work it streams
        // after that finish lists it working again, as only the stream will
        // end it then.
        if working && !was_working {
            self.settled.retain(|settled| *settled != known.subagent);
        }
        let watched = !working
            && (self.background.contains(&known.subagent)
                || self.settled.contains(&known.subagent));
        if !new_row && working != was_working && !known.calls.has_requests() && !watched {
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

    /// Has a call that names agents by their conversations name them as this
    /// chat lists them. A call that reached one no longer kept is left as it
    /// is, which reads as an agent without a name.
    pub fn address(&self, session: Option<&str>, content: &mut ItemContent) {
        let ItemContent::Tool { name, input, .. } = content else {
            return;
        };
        let is_antigravity = matches!(antigravity_tool(name), "send_message" | "manage_subagents");
        let is_muse = matches!(
            name.as_str(),
            "subagent_send_message"
                | "subagent_wait"
                | "subagent_read_result"
                | "subagent_status"
                | "subagent_cancel"
        );
        if !is_antigravity && !is_muse {
            return;
        }
        let Ok(mut value) = serde_json::from_str::<Value>(input) else {
            return;
        };
        let Some(fields) = value.as_object_mut() else {
            return;
        };
        let mut named = false;
        let agents = fields.iter_mut().flat_map(|(field, value)| {
            if is_antigravity {
                match (field.as_str(), value) {
                    ("Recipient", agent) => std::slice::from_mut(agent),
                    ("ConversationIds", Value::Array(agents)) => agents.as_mut_slice(),
                    _ => &mut [],
                }
            } else if is_muse && matches!(field.as_str(), "subagent_id" | "agent_path") {
                std::slice::from_mut(value)
            } else {
                &mut []
            }
        });
        for agent in agents {
            let Some(id) = agent.as_str() else { continue };
            let listed = if Some(id) == session {
                Some("the main conversation")
            } else {
                self.listed_as(id)
            };
            if let Some(listed) = listed {
                *agent = listed.into();
                named = true;
            }
        }
        if named {
            *input = value.to_string();
        }
    }

    /// What the conversation `child` is listed under.
    pub fn listed_as(&self, child: &str) -> Option<&str> {
        self.muse_aliases
            .get(child)
            .map(String::as_str)
            .or_else(|| {
                self.children
                    .get(child)
                    .map(|known| known.subagent.as_str())
            })
            .or_else(|| {
                self.watch
                    .iter()
                    .find(|(_, watch)| watch.child.as_deref() == Some(child))
                    .map(|(listed, _)| listed.as_str())
            })
            .or_else(|| {
                self.evicted
                    .iter()
                    .find(|(evicted, _)| evicted == child)
                    .map(|(_, listed)| listed.as_str())
            })
    }

    /// Settles a Muse subagent when a pushed `subagent_result` report arrives
    /// for `sender` (`subagent_id` or `agent_path`), returning its listed ID if
    /// matched and any subagent lifecycle events to emit.
    pub fn report_delivered(&mut self, sender: &str, live: bool) -> (Option<String>, Vec<Event>) {
        let Some(listed_id) = self.listed_as(sender).map(str::to_owned) else {
            return (None, Vec::new());
        };
        let mut events = Vec::new();
        if live && self.is_live(&listed_id) {
            self.live.retain(|id| id != &listed_id);
            events.push(ended(listed_id.clone(), ToolStatus::Succeeded));
        }
        (Some(listed_id), events)
    }

    /// Records Muse `subagent_id` and `agent_path` aliases from a
    /// `subagent_spawn` call's `rawOutput` or JSON text content.
    fn record_muse_aliases(&mut self, call_id: &str, update: &Value) {
        let listed_id = listed(call_id);
        let mut candidates = Vec::new();
        let mut collect = |value: &Value| {
            for key in ["subagent_id", "agent_path"] {
                if let Some(alias) = value[key]
                    .as_str()
                    .map(str::trim)
                    .filter(|alias| !alias.is_empty())
                {
                    candidates.push(alias.to_owned());
                }
            }
        };
        if update["rawOutput"].is_object() {
            collect(&update["rawOutput"]);
        }
        if let Some(content) = update["content"].as_array() {
            for block in content {
                if let Some(text) = block["content"]["text"].as_str()
                    && let Ok(parsed) = serde_json::from_str::<Value>(text.trim())
                    && parsed.is_object()
                {
                    collect(&parsed);
                }
            }
        }
        for alias in candidates {
            if !self.muse_aliases.contains_key(&alias) {
                while self.muse_alias_order.len() >= MAX_INVOCATIONS * 2 {
                    if let Some(oldest) = self.muse_alias_order.pop_front() {
                        self.muse_aliases.remove(&oldest);
                    }
                }
                self.muse_alias_order.push_back(alias.clone());
            }
            self.muse_aliases.insert(alias, listed_id.clone());
        }
    }

    /// The listing of the call that the parent's conversation says started
    /// `child`.
    fn spawned_as(&self, child: &str) -> Option<String> {
        self.watch
            .iter()
            .find(|(id, watch)| id.starts_with("tool:") && watch.child.as_deref() == Some(child))
            .map(|(id, _)| id.clone())
    }

    /// Whether the conversation `child` shows as another subagent's than
    /// `id`. One can be listed twice until the child that asked is known to
    /// be the call's, and is read for the listing its steps are under.
    fn shown_as_another(&self, id: &str, child: &str) -> bool {
        self.children
            .get(child)
            .is_some_and(|known| known.subagent != id)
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
                let Some(id) = self
                    .spawned_as(&child.id)
                    .or_else(|| self.recorded_invocation(session, &child.id))
                else {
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
        if let Some(watch) = self.watch.remove(id)
            && let Some(merged) = self.watch.get_mut(target)
        {
            if merged.child.is_none() {
                *merged = watch;
            } else if merged.child == watch.child {
                // Its rows go over, so it is read on from where they end.
                merged.steps.merge(watch.steps);
                merged.noted |= watch.noted;
            }
        }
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

    /// Whether the subagent whose call `id` is was found among those the
    /// conversation started, rather than listed for want of a match.
    pub fn is_matched(&self, id: &str) -> bool {
        self.owner(id)
            .is_some_and(|owner| child_of(id) != Some(owner))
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
        // Its parent may have named a child since the last look, and one may
        // have finished.
        if let Some(session) = session
            && let Some(records) = self.records.take()
        {
            self.find_children(&records, session);
            self.records = Some(records);
        }
        self.reconcile(session, &mut events);
        if let Some(session) = session
            && let Some(records) = self.records.take()
        {
            self.read_steps(&records, session, false, &mut events);
            self.records = Some(records);
        }
        let stopped = stop_background || outcome == Kind::Cancelled;
        let mut told_in_part = Vec::new();
        for child in self.children.values_mut() {
            let attached = self.live.contains(&child.subagent);
            if !attached && !stop_background {
                continue;
            }
            // Its own conversation is more certain than the tool steps the
            // stream may have left open.
            let finished = self
                .watch
                .get(&child.subagent)
                .is_some_and(|watch| watch.finished.is_some());
            let working = !finished && child.calls.has_confirmed_work();
            let waiting = child.calls.has_requests();
            if attached && (working || waiting) && !stopped {
                self.live.retain(|id| id != &child.subagent);
                // Its conversation, where known, says when it finishes:
                // the stream may end a tool while it still works.
                if self
                    .watch
                    .get(&child.subagent)
                    .is_some_and(|watch| watch.child.is_some())
                    && self.background.len() < MAX_INVOCATIONS
                {
                    self.background.push(child.subagent.clone());
                } else if !finished {
                    told_in_part.push(child.subagent.clone());
                }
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
        for id in told_in_part {
            events.extend(self.missing_steps(&id));
        }
        let status = match outcome {
            Kind::Succeeded => ToolStatus::Succeeded,
            Kind::Cancelled => ToolStatus::Stopped,
            _ => ToolStatus::Ended,
        };
        if stopped {
            for id in std::mem::take(&mut self.background) {
                self.close_steps(&id, ToolStatus::Stopped, &mut events);
                events.push(detached(id, ToolStatus::Stopped, false));
            }
        }
        for id in std::mem::take(&mut self.live) {
            if self.finished(&id) {
                continue;
            }
            // Its conversation shows it still at work: it goes on after the
            // turn, and is watched until it finishes.
            if !stopped && self.records_working(&id) && self.background.len() < MAX_INVOCATIONS {
                events.push(detached(id.clone(), ToolStatus::Running, false));
                self.background.push(id);
            } else {
                self.close_steps(&id, status, &mut events);
                events.push(ended(id, status));
            }
        }
        let background = &self.background;
        self.watch.retain(|id, _| background.contains(id));
        self.spawn_cursor = None;
        self.parent_stamp = None;
        self.spawned.clear();
        self.next_look = (!self.background.is_empty()).then(|| Instant::now() + LOOK_INTERVAL);
        self.recheck = false;
        self.unmatched.clear();
        self.provisional.clear();
        self.next_invocation = 0;
        self.incomplete = false;
        self.held.clear();
        events
    }

    /// Takes the subagent the `invoke_subagent` call `id` was to start off
    /// the list, when the call failed or will not run: it never ran, and no
    /// child can be its. One a child is already known to be did run, and
    /// ends as `status`.
    pub fn unstarted(&mut self, id: &str, status: ToolStatus) -> Option<Event> {
        let subagent = listed(id);
        // One still held was never listed.
        self.held.retain(|held| held.subagent != subagent);
        let index = self.live.iter().position(|live| *live == subagent)?;
        let ran = self.has_child(&subagent);
        self.live.remove(index);
        self.watch.remove(&subagent);
        self.unmatched.retain(|call| call.id != subagent);
        Some(if ran {
            ended(subagent, status)
        } else {
            Event::SubagentRetired { id: subagent }
        })
    }

    /// Whether a child's conversation is known to be `subagent`'s.
    fn has_child(&self, subagent: &str) -> bool {
        self.children
            .values()
            .any(|child| child.subagent == subagent)
            || self
                .watch
                .get(subagent)
                .is_some_and(|watch| watch.child.is_some())
            || self.evicted.iter().any(|(_, listed)| listed == subagent)
    }

    /// Whether `subagent` is one of this turn's.
    pub fn is_live(&self, subagent: &str) -> bool {
        self.live.iter().any(|live| live == subagent)
    }

    /// Whether a subagent of this turn is still at work.
    pub fn working(&self) -> bool {
        self.live.iter().any(|id| !self.finished(id))
    }

    /// Whether the records show subagent `id` at work.
    fn records_working(&self, id: &str) -> bool {
        self.watch
            .get(id)
            .and_then(|watch| watch.state)
            .is_some_and(|state| state.status.is_none())
    }

    /// Whether the records show this turn's subagent `id` has finished.
    fn finished(&self, id: &str) -> bool {
        self.watch
            .get(id)
            .is_some_and(|watch| watch.finished.is_some())
    }

    /// Notes where the parent's conversation stood as the turn began, so
    /// that only the turn's own spawns are read.
    pub fn turn_started(&mut self, session: Option<&str>) {
        self.spawn_cursor = self
            .records
            .as_ref()
            .zip(session)
            .and_then(|(records, session)| records.latest_step(session));
        self.parent_stamp = None;
        self.spawned.clear();
    }

    /// When this turn's subagents are next to be looked at.
    pub fn next_look(&self) -> Option<Instant> {
        self.next_look
    }

    /// Has the next look read the finished subagents too: the parent, or
    /// one of them, has acted, and may have given one more work. Nothing
    /// else reads a finished subagent's conversation.
    pub fn stir(&mut self) {
        if self.live.iter().any(|id| self.finished(id)) {
            self.recheck = true;
            self.next_look
                .get_or_insert_with(|| Instant::now() + LOOK_INTERVAL);
        }
    }

    /// Lists each of this turn's subagents that its conversation shows has
    /// come to rest as finished, and, after [`Self::stir`], each that has
    /// taken up work again as working. A finish is listed only once two
    /// looks agree, as a model reply can rest briefly before the tools it
    /// calls are under way. A look costs a stat of each working subagent's
    /// database, and indexed queries of those that changed.
    pub fn look(&mut self, now: Instant, session: Option<&str>) -> Vec<Event> {
        let mut events = Vec::new();
        if self.next_look.is_none_or(|at| at > now) {
            return events;
        }
        self.next_look = None;
        let Some(session) = session else {
            return events;
        };
        let Some(records) = self.records.take() else {
            return events;
        };
        let recheck = std::mem::take(&mut self.recheck);
        self.find_children(&records, session);
        self.read_steps(&records, session, recheck, &mut events);
        self.look_at_children(&records, session, recheck, &mut events);
        self.records = Some(records);
        // A subagent of an earlier turn that finished is let go.
        let watch = &mut self.watch;
        let settled = &mut self.settled;
        let mut finished_now = Vec::new();
        self.background.retain(|id| {
            let finished = watch.get(id).is_none_or(|watch| watch.finished.is_some());
            if finished {
                watch.remove(id);
                if settled.len() == MAX_INVOCATIONS {
                    settled.pop_front();
                }
                settled.push_back(id.clone());
                finished_now.push(id.clone());
            }
            !finished
        });
        // What it streamed is over with it, so that new work it streams
        // lists it working again.
        for child in self
            .children
            .values_mut()
            .filter(|child| finished_now.contains(&child.subagent))
        {
            events.extend(child.settle_steps(CallEnd::Forgotten));
        }
        let working = self
            .live
            .iter()
            .chain(&self.background)
            .filter_map(|id| self.watch.get(id))
            .any(|watch| watch.finished.is_none());
        let revisit = self.watch.values().any(|watch| watch.revisits > 0);
        self.next_look = (working || self.recheck || revisit).then(|| now + LOOK_INTERVAL);
        events
    }

    fn look_at_children(
        &mut self,
        records: &Records,
        session: &str,
        recheck: bool,
        events: &mut Vec<Event>,
    ) {
        let mut came_to_rest = Vec::new();
        for id in self.live.iter().chain(&self.background) {
            let background = !self.live.contains(id);
            let elsewhere = self
                .watch
                .get(id)
                .and_then(|watch| watch.child.as_deref())
                .is_some_and(|child| self.shown_as_another(id, child));
            let Some(watch) = self.watch.get_mut(id) else {
                continue;
            };
            let finished = watch.finished.is_some();
            if finished && !recheck && watch.revisits == 0 {
                continue;
            }
            // A read the parent's act asked for is tried again, a few looks
            // at most, while the conversation is missing or busy.
            let retry = match (finished, recheck) {
                (false, _) => 0,
                (true, true) => REVISITS,
                (true, false) => watch.revisits - 1,
            };
            watch.revisits = 0;
            let Some(child) = watch.child.as_deref() else {
                continue;
            };
            let stamp = records.stamp(child);
            // One watched after its turn that has long shown nothing new is
            // let go.
            if background && !finished {
                // A command it streams, such as a server, can run for hours
                // without its conversation changing; the stream ends that.
                let streaming = self
                    .children
                    .values()
                    .any(|child| child.subagent == *id && child.calls.has_confirmed_work());
                watch.quiet = if !streaming && (stamp.is_none() || watch.stamp == stamp) {
                    watch.quiet + 1
                } else {
                    0
                };
                if watch.quiet >= BACKGROUND_QUIET_LOOKS {
                    watch.finished = Some(watch.state.map_or(0, |state| state.step));
                    came_to_rest.push((id.clone(), ToolStatus::Ended));
                    events.push(detached(id.clone(), ToolStatus::Ended, false));
                    continue;
                }
            }
            // A conversation that is missing, or changed but cannot be read
            // as while agy writes it, is read at the next look rather than
            // taken as it was.
            let Some(stamp) = stamp else {
                watch.revisits = retry;
                continue;
            };
            let previous = watch.state;
            let changed = watch.stamp != Some(stamp);
            if changed {
                let Some(state) = records.child(child) else {
                    watch.revisits = retry;
                    continue;
                };
                watch.stamp = Some(stamp);
                watch.state = Some(state);
            }
            let Some(state) = watch.state else {
                continue;
            };
            // A finish, or a new one after more work, is taken once two
            // looks agree.
            let settled = state.status.filter(|_| previous == Some(state));
            // Its last steps are shown before it is listed finished, unless
            // they can't be read.
            if watch.steps.stamp != Some(stamp) && !elsewhere {
                if watch.misses < REVISITS {
                    watch.misses += 1;
                    watch.revisits = watch.revisits.max(u8::from(finished));
                    continue;
                }
            } else {
                watch.misses = 0;
            }
            match watch.finished {
                None => {
                    let status = settled.or_else(|| {
                        // A stopped child no longer writes, and may leave a
                        // step live.
                        (!changed && records.killed(session, child)).then_some(ToolStatus::Stopped)
                    });
                    if let Some(status) = status {
                        watch.finished = Some(state.step);
                        came_to_rest.push((id.clone(), status));
                        events.push(if background {
                            detached(id.clone(), status, false)
                        } else {
                            ended(id.clone(), status)
                        });
                    }
                }
                Some(step) if state.step > step => match settled {
                    Some(status) => {
                        watch.finished = Some(state.step);
                        came_to_rest.push((id.clone(), status));
                        events.push(ended(id.clone(), status));
                    }
                    None if state.status.is_none() => {
                        watch.finished = None;
                        events.push(resumed(id.clone()));
                    }
                    // Finished again: the next look confirms it.
                    None => self.recheck = true,
                },
                Some(_) => {}
            }
        }
        for (id, status) in came_to_rest {
            self.close_steps(&id, status, events);
        }
    }

    /// Shows what the watched subagents' conversations have that was not
    /// shown: of those at work, and with `recheck` of the finished ones too.
    fn read_steps(
        &mut self,
        records: &Records,
        session: &str,
        recheck: bool,
        events: &mut Vec<Event>,
    ) {
        let listed: Vec<String> = self.live.iter().chain(&self.background).cloned().collect();
        for id in listed {
            let Some(watch) = self.watch.get(&id) else {
                continue;
            };
            if watch.finished.is_some() && !recheck && watch.revisits == 0 {
                continue;
            }
            let Some(child) = watch.child.clone() else {
                continue;
            };
            if self.shown_as_another(&id, &child) {
                continue;
            }
            let Some(watch) = self.watch.get_mut(&id) else {
                continue;
            };
            let stamp = records.stamp(&child);
            if stamp.is_some() && stamp == watch.steps.stamp {
                watch.behind = false;
                continue;
            }
            // agy may have changed it during the first read.
            let news = records
                .steps(&child, &mut watch.steps)
                .or_else(|| records.steps(&child, &mut watch.steps));
            watch.behind = news.is_none();
            let Some(news) = news else {
                continue;
            };
            if std::mem::take(&mut watch.noted) {
                events.push(Event::SubagentItemsRemoved {
                    id: id.clone(),
                    ids: vec![MISSING_ID.to_owned()],
                });
            }
            self.told(Some(session), &id, &child, news, events);
        }
    }

    /// Adds what the conversation `child` shows to the transcript of the
    /// subagent listed as `id`. A call the stream is telling is shown as it
    /// tells it, with the reader's own answers to it, until the conversation
    /// has the end of it, and all that came of it.
    fn told(
        &mut self,
        session: Option<&str>,
        id: &str,
        child: &str,
        news: News,
        events: &mut Vec<Event>,
    ) {
        let mut streamed = self.children.get_mut(child).map(|child| &mut child.calls);
        let mut gone = news.gone;
        gone.retain(|row| {
            let call = row.strip_prefix("tool:").unwrap_or(row);
            !streamed.as_ref().is_some_and(|calls| calls.contains(call))
        });
        if !gone.is_empty() {
            events.push(Event::SubagentItemsRemoved {
                id: id.to_owned(),
                ids: gone,
            });
        }
        let mut items = Vec::new();
        for Shown { mut item, ended } in news.rows {
            if let Some(call) = item.id.strip_prefix("tool:").map(str::to_owned) {
                let calls = streamed
                    .as_deref_mut()
                    .filter(|calls| calls.contains(&call));
                let streams = calls.is_some();
                let (saved, told) = calls.map_or((None, None), |calls| {
                    let saved = ended.as_ref().and_then(|update| calls.saved(update));
                    (saved, calls.shown(&call))
                });
                if ended.is_some()
                    && (saved.is_some() || !streams)
                    && let Some(watch) = self.watch.get_mut(id)
                {
                    watch.steps.end(&call);
                }
                if let Some((_, content)) = saved.or(told) {
                    item.content = content;
                }
            }
            items.push(item);
        }
        for item in &mut items {
            self.address(session, &mut item.content);
        }
        if !items.is_empty() {
            events.push(Event::SubagentHistory {
                id: id.to_owned(),
                items,
            });
        }
    }

    /// Ends the steps its conversation left under way as the subagent `id`
    /// comes to rest as `status`, and says so if its steps could not be read.
    fn close_steps(&mut self, id: &str, status: ToolStatus, events: &mut Vec<Event>) {
        if let Some(watch) = self.watch.get_mut(id) {
            let children = &self.children;
            let running = watch.steps.settle().into_iter().filter(|row| {
                // The stream's own calls are settled as what it told.
                let call = row.strip_prefix("tool:").unwrap_or(row);
                !child_of(call)
                    .and_then(|child| children.get(child))
                    .is_some_and(|child| child.calls.contains(call))
            });
            events.extend(running.map(|row| Event::ToolSettlement {
                parent: Some(id.to_owned()),
                id: row,
                status: match status {
                    ToolStatus::Stopped => ToolStatus::Stopped,
                    _ => ToolStatus::Ended,
                },
                exit_code: None,
                detail: None,
            }));
        }
        events.extend(self.missing_steps(id));
    }

    /// Says that the transcript of the subagent `id` has only some of what it
    /// did, where its own conversation has more that could not be read.
    fn missing_steps(&mut self, id: &str) -> Option<Event> {
        let streamed = self.children.values().any(|child| child.subagent == id);
        let missing = match self.watch.get(id) {
            Some(watch) if watch.steps.stamp.is_some() => watch.behind,
            _ => streamed,
        };
        if !self.told_in_part || !missing {
            return None;
        }
        if let Some(watch) = self.watch.get_mut(id) {
            watch.noted = true;
        }
        Some(Event::SubagentHistory {
            id: id.to_owned(),
            items: vec![Item {
                id: MISSING_ID.into(),
                role: Role::System,
                content: ItemContent::Text {
                    text: STEPS_MISSING.into(),
                    thinking: false,
                    phase: Phase::Final,
                },
                started_at: None,
                at: None,
            }],
        })
    }

    /// What the newest subagents of the conversation just reopened did. Its
    /// replay lists them and tells none of their steps.
    pub fn reopened(&mut self, session: &str) -> Vec<Event> {
        let mut events = Vec::new();
        let Some(records) = self.records.take() else {
            return events;
        };
        let newest = self.invocations.iter().rev().take(REOPENED);
        let calls: Vec<String> = newest.map(|(call, _)| call.clone()).collect();
        let spawned = spawned_by(&records, session, &calls);
        for call in &calls {
            let Some(child) = spawned.get(call) else {
                continue;
            };
            let mut reading = Reading::default();
            let Some(mut news) = records.steps(child, &mut reading) else {
                continue;
            };
            // What was under way ended with the process that ran it.
            let running = reading.settle();
            for row in news
                .rows
                .iter_mut()
                .filter(|row| running.contains(&row.item.id))
            {
                row.item.settle_tool(ToolStatus::Ended, None, None, None);
            }
            let id = listed(call);
            self.told(Some(session), &id, child, news, &mut events);
            if let Some(status) = records.child(child).and_then(|state| state.status) {
                events.push(ended(id, status));
            }
        }
        self.records = Some(records);
        events
    }

    /// Learns the conversation of each watched subagent from the call that
    /// started it, or from the child it was matched to.
    fn find_children(&mut self, records: &Records, session: &str) {
        let mut calls = false;
        for (id, watch) in &mut self.watch {
            if watch.child.is_some() {
                continue;
            }
            if id.starts_with("tool:") {
                watch.child = self
                    .children
                    .iter()
                    .find(|(_, child)| child.subagent == *id)
                    .map(|(child, _)| child.clone());
                calls |= watch.child.is_none();
            } else if uuid::Uuid::try_parse(id).is_ok() {
                watch.child = Some(id.clone());
            }
        }
        if !calls {
            return;
        }
        let stamp = records.stamp(session);
        if stamp.is_some() && stamp != self.parent_stamp {
            self.read_spawns(records, session, stamp);
        }
        for (id, watch) in &mut self.watch {
            if watch.child.is_none()
                && let Some((_, Some(child))) = self.spawned.get(id)
            {
                watch.child = Some(child.clone());
            }
        }
    }

    /// Reads the parent's spawns since the last read, and again each read
    /// before agy named its child.
    fn read_spawns(&mut self, records: &Records, session: &str, stamp: Option<Stamp>) {
        for (step, child) in self.spawned.values_mut() {
            if child.is_none() {
                *child = records
                    .spawn_at(session, *step)
                    .and_then(|spawn| spawn.child);
            }
        }
        let mut after = self.spawn_cursor.unwrap_or_default();
        for _ in 0..SCANS_PER_LOOK {
            let Some(scan) = records.spawns(session, after) else {
                return;
            };
            for spawn in scan.spawns {
                let id = listed(&spawn.call);
                // Full, the earliest spawn no call has asked for gives way:
                // one of an earlier turn, read when the turn's start could
                // not be.
                if self.spawned.len() >= MAX_SPAWNED && !self.spawned.contains_key(&id) {
                    let watch = &self.watch;
                    let Some(earliest) = self
                        .spawned
                        .iter()
                        .filter(|(id, _)| !watch.contains_key(*id))
                        .min_by_key(|(_, (step, _))| *step)
                        .map(|(id, _)| id.clone())
                    else {
                        continue;
                    };
                    self.spawned.remove(&earliest);
                }
                self.spawned.insert(id, (spawn.step, spawn.child));
            }
            after = scan.through;
            self.spawn_cursor = Some(after);
            if scan.complete {
                self.parent_stamp = stamp;
                return;
            }
        }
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

/// The child each of `calls` started, where the latest steps of the
/// conversation `session` say. The newest are read first, and no more of them
/// than it takes.
fn spawned_by(records: &Records, session: &str, calls: &[String]) -> HashMap<String, String> {
    let mut spawned = HashMap::new();
    let Some(mut before) = records.latest_step(session).filter(|_| !calls.is_empty()) else {
        return spawned;
    };
    for _ in 0..REOPENED_SCANS {
        // The first step is 0.
        let after = (before - super::subagent_records::SCAN_STEPS).max(-1);
        let Some(scan) = records.spawns(session, after) else {
            break;
        };
        for spawn in scan.spawns {
            if let Some(child) = spawn.child
                && calls.contains(&spawn.call)
            {
                spawned.entry(spawn.call).or_insert(child);
            }
        }
        if after < 0 || spawned.len() == calls.len() {
            break;
        }
        before = after;
    }
    spawned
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

/// Lists the subagent `id` of this turn as `status`.
fn ended(id: String, status: ToolStatus) -> Event {
    Event::Subagent {
        id,
        kind: String::new(),
        description: String::new(),
        status: Some(status),
        background: None,
        model: None,
        waiting: Some(false),
        detail: None,
    }
}

/// A finished subagent at work again. Whether it waits on the reader is
/// left as it was: its request may have come before this look.
fn resumed(id: String) -> Event {
    Event::Subagent {
        id,
        kind: String::new(),
        description: String::new(),
        status: Some(ToolStatus::Running),
        background: None,
        model: None,
        waiting: None,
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

#[cfg(test)]
mod tests {
    use super::super::saved_history::fixture::runs;
    use super::*;
    use crate::model::LaunchRecipe;
    use serde_json::json;

    const SESSION: &str = "c25e32a9-5629-4617-889f-844d0916b3ff";
    const CHILD: &str = "11111111-1111-4111-8111-111111111111";

    fn records_for(home: &std::path::Path) -> Records {
        let mut recipe = LaunchRecipe {
            program: "/opt/fake-acp-agent".into(),
            arguments: Vec::new(),
            working_directory: "/work/project".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        recipe
            .environment
            .insert("HOME".into(), home.to_str().unwrap().into());
        Records::for_launch(&recipe).unwrap()
    }

    fn conversation(home: &std::path::Path, id: &str) -> rusqlite::Connection {
        let dir = home.join(".gemini/antigravity-cli/conversations");
        std::fs::create_dir_all(&dir).unwrap();
        let db = rusqlite::Connection::open(dir.join(format!("{id}.db"))).unwrap();
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS steps (idx INTEGER PRIMARY KEY,
                 step_type INTEGER NOT NULL DEFAULT 0, status INTEGER NOT NULL DEFAULT 0,
                 step_payload BLOB, step_format INTEGER NOT NULL DEFAULT 0, metadata BLOB)",
        )
        .unwrap();
        db
    }

    fn spawn_step(home: &std::path::Path, step: i64, call: &str, child: &str) {
        fn field(number: u64, value: &[u8]) -> Vec<u8> {
            fn encode(mut value: u64, output: &mut Vec<u8>) {
                while value >= 128 {
                    output.push((value as u8 & 127) | 128);
                    value >>= 7;
                }
                output.push(value as u8);
            }
            let mut output = Vec::new();
            encode((number << 3) | 2, &mut output);
            encode(value.len() as u64, &mut output);
            output.extend(value);
            output
        }
        let tool_call = [field(1, call.as_bytes()), field(2, b"invoke_subagent")].concat();
        let mut payload = field(5, &field(4, &tool_call));
        let agent = field(5, &field(1, child.as_bytes()));
        let title = [field(9, &field(1, b"Started ")), field(9, &agent)].concat();
        payload.extend(field(140, &field(2, &field(3, &title))));
        conversation(home, SESSION)
            .execute(
                "INSERT OR REPLACE INTO steps VALUES (?1, 132, 3, ?2, 0, NULL)",
                rusqlite::params![step, payload],
            )
            .unwrap();
    }

    fn write_step(
        home: &std::path::Path,
        id: &str,
        index: i64,
        (kind, payload): (i64, Vec<u8>),
        done: bool,
    ) {
        conversation(home, id)
            .execute(
                "INSERT OR REPLACE INTO steps VALUES (?1, ?2, ?3, ?4, 0, NULL)",
                rusqlite::params![index, kind, if done { 3 } else { 2 }, payload],
            )
            .unwrap();
    }

    #[test]
    fn merging_provisional_child_with_unread_steps_preserves_target_reading() {
        let home = tempfile::tempdir().unwrap();
        let mut subagents = Subagents::new(Some(records_for(home.path())), true);
        subagents.turn_started(Some(SESSION));
        for call in ["call_1", "call_2"] {
            subagents.invoked(
                &json!({
                    "toolCallId": call,
                    "name": "invoke_subagent",
                    "status": "completed",
                    "rawInput": {"Role": "Checker", "Prompt": "Check changes"}
                }),
                true,
            );
        }
        spawn_step(home.path(), 3, "call_1", CHILD);
        write_step(home.path(), CHILD, 0, runs("a", "git log", "plum", 3), true);
        write_step(home.path(), CHILD, 1, runs("b", "sleep 5", "", 2), false);

        let at = subagents.next_look().unwrap();
        let looked = subagents.look(at, Some(SESSION));
        assert!(
            looked
                .iter()
                .any(|event| matches!(event, Event::SubagentHistory { id, .. } if id == "tool:call_1"))
        );
        assert!(subagents.watch["tool:call_1"].steps.stamp.is_some());
        assert!(
            subagents.watch["tool:call_1"]
                .steps
                .has_ended(&format!("{CHILD}:a"))
        );

        // Provisional child arrives with an unread Watch (`steps.stamp == None`)
        // before settlement merges it into `tool:call_1`.
        subagents.live.push(CHILD.to_owned());
        subagents.provisional.push(ProvisionalChild {
            id: CHILD.to_owned(),
            invocation_cutoff: subagents.next_invocation,
        });
        subagents.children.insert(
            CHILD.to_owned(),
            Child {
                subagent: CHILD.to_owned(),
                calls: Calls::default(),
            },
        );
        subagents.watch.insert(
            CHILD.to_owned(),
            Watch {
                child: Some(CHILD.to_owned()),
                ..Watch::default()
            },
        );

        let settled = subagents.settle(Kind::Succeeded, Some(SESSION), false);
        assert!(settled.iter().any(|event| matches!(
            event,
            Event::SubagentMerged { from, into } if from == CHILD && into == "tool:call_1"
        )));
        assert!(
            !settled
                .iter()
                .any(|event| matches!(event, Event::SubagentHistory { .. })),
            "preserved reading must not re-read already shown steps: {settled:?}"
        );
        let merged = &subagents.watch["tool:call_1"];
        assert!(merged.steps.stamp.is_some());
        assert!(merged.steps.has_ended(&format!("{CHILD}:a")));

        // Late stream update for an ended call remains suppressed.
        let late = subagents
            .step(
                false,
                &json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": format!("{CHILD}:a"),
                    "kind": "execute",
                    "title": "git log",
                    "status": "completed"
                }),
                true,
                Some(SESSION),
                None,
            )
            .unwrap();
        assert!(
            !late
                .iter()
                .any(|event| matches!(event, Event::SubagentItem { .. })),
            "late stream update for ended call must stay suppressed: {late:?}"
        );

        // Open step from the preserved reading still settles when stopped.
        let stopped = subagents.settle(Kind::Cancelled, Some(SESSION), true);
        assert!(stopped.iter().any(|event| matches!(
            event,
            Event::ToolSettlement {
                parent: Some(parent),
                id,
                status: ToolStatus::Stopped,
                ..
            } if parent == "tool:call_1" && id == &format!("tool:{CHILD}:b")
        )));
    }
}
