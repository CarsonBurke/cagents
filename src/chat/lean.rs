//! Section-versioned chat deltas and lazy subagent transcripts.
//!
//! Legacy `ChatAttach` / `ChatSnapshot` carries up to 32 subagents' full
//! transcripts (up to 2 MiB) before the parent conversation displays, and
//! legacy `Presentation` (`ChatUpdate`) resends `commands`, `skills`, `models`,
//! `text_copy_sources`, and every parent and subagent item ID on every tick
//! (45–130 KiB up to 20×/s).
//!
//! This module replaces both with two capability-gated named operations:
//! - Initial attach and full snapshots strip unviewed subagent `items` and send
//!   compact [`SubagentSummary`] records (~60 bytes each) covering everything
//!   the parent view needs (elapsed times, running activity, whether items
//!   exist, and diagnostic error items).
//! - Incremental updates ([`LeanDelta`]) gate static/slow sections by
//!   [`SectionDigests`], encode transcript order via [`OrderDelta`] (1 byte
//!   when unchanged), and stream [`ChildDelta`] only for the subagent currently
//!   focused by the reader.

use super::{
    BranchPoint, Capabilities, FastMode, FileChangesSummary, ForkMade, HistoryExtent, Item,
    ItemContent, Model, NativeContinuity, PermissionDenial, PermissionSettings, PlanStep,
    PromptSuggestion, QueueRemoval, QueuedMessage, Request, Role, Schedule, SendNow, Skill,
    SlashCommand, Snapshot, Subagent, TextCopySources, ToolStatus, Usage,
    failure::{Failure, command_stop_text, provider_error_text},
    presentation::{ChildUpdate, ItemChange, Presentation, apply_items},
};
use crate::agent::Provider;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::Arc;

/// What a running subagent's newest item says it is doing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubagentActivity {
    #[default]
    Working,
    Thinking,
    Responding,
    RunningCommand,
}

impl SubagentActivity {
    pub fn from_items(items: &[Arc<Item>]) -> Self {
        match items
            .last()
            .filter(|item| item.role == Role::Assistant)
            .map(|item| &item.content)
        {
            Some(ItemContent::Text { thinking: true, .. }) => Self::Thinking,
            Some(ItemContent::Text { .. }) => Self::Responding,
            Some(ItemContent::Command {
                status: ToolStatus::Running,
                ..
            }) => Self::RunningCommand,
            _ => Self::Working,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Working => "Working",
            Self::Thinking => "Thinking",
            Self::Responding => "Responding",
            Self::RunningCommand => "Running command",
        }
    }
}

/// Compact summary of a subagent's transcript, sent in place of its `items`
/// while the reader is not viewing that subagent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentSummary {
    pub id: String,
    pub has_items: bool,
    pub started_at: Option<u64>,
    pub last_at: Option<u64>,
    pub running_activity: SubagentActivity,
    /// Diagnostic error/limit items only (empty for healthy subagents).
    pub error_items: Vec<Arc<Item>>,
    /// ID of the last item when `error_items` is non-empty, so parent failure
    /// attribution can check whether the latest error is still the last step.
    pub last_item_id: Option<String>,
}

/// Whether `item` carries a provider error, stop notice, or failed spawn-agent
/// error needed by parent failure attribution.
pub fn is_diagnostic_item(provider: Provider, item: &Item) -> bool {
    if provider_error_text(provider, item).is_some() || command_stop_text(item).is_some() {
        return true;
    }
    matches!(
        &item.content,
        ItemContent::Tool {
            name,
            output,
            status: ToolStatus::Failed,
            ..
        } if match provider {
            Provider::Claude => matches!(name.as_str(), "Agent" | "Task"),
            Provider::Codex => matches!(name.as_str(), "spawnAgent" | "spawn_agent"),
            Provider::Omp | Provider::Antigravity | Provider::Muse => false,
        } && Failure::parse(provider, output).is_some()
    )
}

impl SubagentSummary {
    pub fn from_subagent(provider: Provider, agent: &Subagent) -> Self {
        let has_items = !agent.items.is_empty();
        let started_at = agent
            .items
            .first()
            .and_then(|item| item.started_at.or(item.at));
        let last_at = agent
            .items
            .iter()
            .rev()
            .find_map(|item| item.at.or(item.started_at));
        let running_activity = if agent.is_running() {
            SubagentActivity::from_items(&agent.items)
        } else {
            SubagentActivity::Working
        };
        let error_items: Vec<Arc<Item>> = agent
            .items
            .iter()
            .filter(|item| is_diagnostic_item(provider, item))
            .cloned()
            .collect();
        let last_item_id = (!error_items.is_empty())
            .then(|| agent.items.last().map(|item| item.id.clone()))
            .flatten();
        Self {
            id: agent.id.clone(),
            has_items,
            started_at,
            last_at,
            running_activity,
            error_items,
            last_item_id,
        }
    }

    /// Update a summary incrementally from a [`ChildUpdate`] when only the
    /// delta is available (for retained-actor responses). Returns `false` if
    /// the child's first or last item ID changed without appearing in
    /// `child.changes`, signaling the caller to refresh from a full snapshot.
    pub fn apply_child_update(
        &mut self,
        provider: Provider,
        running: bool,
        child: &ChildUpdate,
        prev_edges: Option<(Option<&str>, Option<&str>)>,
    ) -> bool {
        self.has_items = !child.order.is_empty();
        if !self.has_items {
            self.started_at = None;
            self.last_at = None;
            self.running_activity = SubagentActivity::Working;
            self.error_items.clear();
            self.last_item_id = None;
            return true;
        }
        let first_id = child.order.first().map(String::as_str);
        let last_id = child.order.last().map(String::as_str);
        let mut saw_first = false;
        let mut saw_last = false;
        let mut exact_errors = true;
        for change in &child.changes {
            let (ItemChange::Replace(item) | ItemChange::Append { item, .. }) = change;
            if first_id == Some(item.id.as_str()) {
                saw_first = true;
                let ts = item.started_at.or(item.at);
                if ts.is_some() {
                    self.started_at = ts;
                }
            }
            if last_id == Some(item.id.as_str()) {
                saw_last = true;
                let ts = item.at.or(item.started_at);
                if ts.is_some() {
                    self.last_at = ts;
                }
                if running {
                    self.running_activity = match (&item.role, &item.content) {
                        (Role::Assistant, ItemContent::Text { thinking: true, .. }) => {
                            SubagentActivity::Thinking
                        }
                        (Role::Assistant, ItemContent::Text { .. }) => SubagentActivity::Responding,
                        (
                            Role::Assistant,
                            ItemContent::Command {
                                status: ToolStatus::Running,
                                ..
                            },
                        ) => SubagentActivity::RunningCommand,
                        _ => SubagentActivity::Working,
                    };
                }
            }
            match change {
                ItemChange::Replace(item) => {
                    if is_diagnostic_item(provider, item) {
                        if let Some(existing) =
                            self.error_items.iter_mut().find(|e| e.id == item.id)
                        {
                            *existing = Arc::new(item.clone());
                        } else {
                            self.error_items.push(Arc::new(item.clone()));
                        }
                    } else {
                        self.error_items.retain(|e| e.id != item.id);
                    }
                }
                ItemChange::Append { item, suffix, .. } => {
                    // `Append.item` leaves the streamed body empty, so any append
                    // to a tracked error item or diagnostic-capable role/status
                    // asks the caller to refresh from the full snapshot.
                    if !suffix.is_empty()
                        && (self.error_items.iter().any(|e| e.id == item.id)
                            || may_be_diagnostic_append(item))
                    {
                        exact_errors = false;
                    }
                }
            }
        }
        if !running {
            self.running_activity = SubagentActivity::Working;
        }
        self.error_items
            .retain(|item| child.order.iter().any(|id| id == &item.id));
        self.last_item_id = (!self.error_items.is_empty())
            .then(|| child.order.last().cloned())
            .flatten();
        exact_errors
            && match prev_edges {
                Some((prev_first, prev_last)) => {
                    (first_id == prev_first || saw_first) && (last_id == prev_last || saw_last)
                }
                None => saw_first && saw_last,
            }
    }
}

/// Whether a non-empty [`ItemChange::Append`] could carry or alter a diagnostic
/// error (system/tool/command failure or error text carrier).
pub fn may_be_diagnostic_append(item: &Item) -> bool {
    item.role == Role::System
        || matches!(
            &item.content,
            ItemContent::Command {
                status: ToolStatus::Failed | ToolStatus::Stopped,
                ..
            } | ItemContent::Tool {
                status: ToolStatus::Failed | ToolStatus::Stopped,
                ..
            }
        )
}

/// All fields of [`Subagent`] except its transcript `items`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentHeader {
    pub id: String,
    pub kind: String,
    pub description: String,
    pub status: ToolStatus,
    pub model: Option<String>,
    pub waiting: bool,
    pub detail: String,
    pub background: bool,
}

impl SubagentHeader {
    pub fn from_subagent(agent: &Subagent) -> Self {
        Self {
            id: agent.id.clone(),
            kind: agent.kind.clone(),
            description: agent.description.clone(),
            status: agent.status,
            model: agent.model.clone(),
            waiting: agent.waiting,
            detail: agent.detail.clone(),
            background: agent.background,
        }
    }

    pub fn into_subagent(self, items: Vec<Arc<Item>>) -> Subagent {
        Subagent {
            id: self.id,
            kind: self.kind,
            description: self.description,
            status: self.status,
            model: self.model,
            waiting: self.waiting,
            detail: self.detail,
            background: self.background,
            items,
        }
    }
}

/// 64-bit FNV-1a content digests for the static/slow-changing sections of a
/// [`Snapshot`]. Sections whose digest matches the client's are omitted from
/// [`LeanDelta`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionDigests {
    pub capabilities: u64,
    pub commands: u64,
    pub skills: u64,
    pub models: u64,
    pub file_changes: u64,
    pub text_copy_sources: u64,
    pub subagents: u64,
}

struct Fnv64(u64);

impl Fnv64 {
    const OFFSET: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x00000100000001b3;

    fn new() -> Self {
        Self(Self::OFFSET)
    }

    fn finish(self) -> u64 {
        // Reserve 0 for "absent/default" so a real digest never collides with Default.
        if self.0 == 0 { 1 } else { self.0 }
    }
}

impl io::Write for Fnv64 {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut hash = self.0;
        for &byte in buf {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(Self::PRIME);
        }
        self.0 = hash;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn digest_of<T: Serialize + ?Sized>(value: &T) -> u64 {
    let mut hasher = Fnv64::new();
    let _ = postcard::to_io(value, &mut hasher);
    hasher.finish()
}

impl SectionDigests {
    pub fn of(snapshot: &Snapshot, summaries: &[SubagentSummary]) -> Self {
        let headers: Vec<SubagentHeader> = snapshot
            .subagents
            .iter()
            .map(SubagentHeader::from_subagent)
            .collect();
        Self::from_parts(snapshot, &headers, summaries)
    }

    pub fn from_parts(
        snapshot: &Snapshot,
        headers: &[SubagentHeader],
        summaries: &[SubagentSummary],
    ) -> Self {
        Self {
            capabilities: digest_of(&snapshot.capabilities),
            commands: digest_of(&snapshot.commands),
            skills: digest_of(&snapshot.skills),
            models: digest_of(&snapshot.models),
            file_changes: digest_of(&(
                snapshot.file_changes.revision,
                &snapshot.file_changes.coverage,
            )),
            text_copy_sources: digest_of(&snapshot.text_copy_sources),
            subagents: digest_of(&(headers, summaries)),
        }
    }
}

/// Structural delta for a transcript's item ID order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderDelta {
    /// Exact same item IDs in the exact same order (1 byte on wire).
    Unchanged,
    /// Previous order followed by these newly appended item IDs.
    Append(Vec<String>),
    /// Full replacement order (paging, eviction, rewrite).
    Full(Vec<String>),
}

impl OrderDelta {
    pub fn between_ids(previous: &[&str], current: &[&str]) -> Self {
        if previous.len() == current.len() && previous == current {
            return Self::Unchanged;
        }
        if current.len() > previous.len() && &current[..previous.len()] == previous {
            return Self::Append(
                current[previous.len()..]
                    .iter()
                    .map(|id| (*id).to_owned())
                    .collect(),
            );
        }
        Self::Full(current.iter().map(|id| (*id).to_owned()).collect())
    }

    pub fn between_items(previous: &[Arc<Item>], current: &[Arc<Item>]) -> Self {
        let prev: Vec<&str> = previous.iter().map(|item| item.id.as_str()).collect();
        let curr: Vec<&str> = current.iter().map(|item| item.id.as_str()).collect();
        Self::between_ids(&prev, &curr)
    }

    pub fn into_order(self, previous: &[Arc<Item>]) -> Vec<String> {
        match self {
            Self::Unchanged => previous.iter().map(|item| item.id.clone()).collect(),
            Self::Append(extra) => previous
                .iter()
                .map(|item| item.id.clone())
                .chain(extra)
                .collect(),
            Self::Full(order) => order,
        }
    }
}

/// Update for the single subagent currently focused by the reader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChildDelta {
    /// Incremental patch against the client's existing items for `id`.
    Update {
        id: String,
        order: OrderDelta,
        changes: Vec<ItemChange>,
    },
    /// Complete items for `id` (sent when first focusing `id` or resyncing).
    Full { id: String, items: Vec<Arc<Item>> },
}

/// Small per-turn / per-tick dynamic fields of [`Snapshot`], excluding `items`
/// and the 7 section-versioned tables.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DynamicFields {
    pub sampled_at: Option<u64>,
    pub generation: u64,
    pub turn_generation: u64,
    pub finished_at: Option<u64>,
    pub requests: Vec<Request>,
    pub selected_model: Option<String>,
    pub reasoning: Option<String>,
    pub fast_mode: Option<FastMode>,
    pub permission_mode: Option<String>,
    pub permissions: Option<PermissionSettings>,
    pub permission_denials: Vec<PermissionDenial>,
    pub usage: Usage,
    pub busy: bool,
    pub detail: String,
    pub session_id: Option<String>,
    pub native_continuity: NativeContinuity,
    pub title: Option<String>,
    pub error: Option<String>,
    pub read_only_reason: Option<String>,
    pub exited: bool,
    pub has_earlier: bool,
    pub has_later: bool,
    pub composer: Option<String>,
    pub prompt_suggestion: Option<PromptSuggestion>,
    pub open_url: Option<(String, String)>,
    pub waiting: bool,
    pub plan: Vec<PlanStep>,
    pub ready: bool,
    pub queued_messages: Vec<QueuedMessage>,
    pub queue_removals: Vec<QueueRemoval>,
    pub history_loading: bool,
    pub interrupt_mode: Option<String>,
    pub branch_points: Vec<BranchPoint>,
    pub forked: Option<String>,
    pub send_now: Option<SendNow>,
    pub reasoning_observed_at: Option<Arc<BTreeMap<String, u64>>>,
    pub history: HistoryExtent,
    pub schedule: Schedule,
    pub provider_parked: bool,
    pub unknown_turn_stopped_by_reader: bool,
    pub compacting: bool,
    pub plan_turn: Option<u64>,
    pub left_running: crate::agent::background::Tasks,
    pub returned_draft: Option<String>,
    pub next_permission_mode: Option<String>,
    pub refused_permission_mode: Option<String>,
    pub left_to_do: Option<String>,
    pub fork_made: Option<ForkMade>,
}

impl DynamicFields {
    /// Extracts dynamic fields from `snapshot` using exhaustive field
    /// destructuring so any field added to [`Snapshot`] is a compile error
    /// until placed here or in a versioned section.
    pub fn from_snapshot(snapshot: &Snapshot) -> Self {
        let Snapshot {
            notification_preview: _,
            sampled_at,
            generation,
            turn_generation,
            #[cfg(feature = "host")]
                scheduled_turn: _,
            #[cfg(feature = "host")]
                parent_turn_active: _,
            #[cfg(feature = "host")]
                turn_confirmed: _,
            #[cfg(feature = "host")]
                ended_turn: _,
            #[cfg(feature = "host")]
                turn_outcome: _,
            #[cfg(feature = "host")]
                turn_awaits_outcome: _,
            #[cfg(feature = "host")]
                reader_stop_accepted: _,
            #[cfg(feature = "host")]
                provider_detail: _,
            finished_at,
            items: _,
            text_copy_sources: _,
            requests,
            request_readings: _,
            request_asked_at: _,
            capabilities: _,
            models: _,
            selected_model,
            active_model: _,
            active_model_revision: _,
            reasoning,
            fast_mode,
            permission_mode,
            permissions,
            permission_denials,
            commands: _,
            skills: _,
            usage,
            busy,
            detail,
            session_id,
            native_continuity,
            title,
            #[cfg(feature = "host")]
                provider_title_cleared: _,
            #[cfg(feature = "host")]
                opening_title: _,
            error,
            read_only_reason,
            exited,
            has_earlier,
            has_later,
            composer,
            prompt_suggestion,
            open_url,
            waiting,
            plan,
            subagents: _,
            subagent_summaries: _,
            background_tasks: _,
            background_commands: _,
            worked_at_exit: _,
            latest: _,
            ready,
            queued_messages,
            #[cfg(feature = "host")]
                unread_prompts: _,
            queue_removals,
            history_loading,
            interrupt_mode,
            branch_points,
            forked,
            file_changes: _,
            send_now,
            reasoning_observed_at,
            history,
            schedule,
            provider_parked,
            unknown_turn_stopped_by_reader,
            compacting,
            plan_turn,
            left_running,
            returned_draft,
            next_permission_mode,
            refused_permission_mode,
            left_to_do,
            fork_made,
        } = snapshot;
        Self {
            sampled_at: *sampled_at,
            generation: *generation,
            turn_generation: *turn_generation,
            finished_at: *finished_at,
            requests: requests.clone(),
            selected_model: selected_model.clone(),
            reasoning: reasoning.clone(),
            fast_mode: fast_mode.clone(),
            permission_mode: permission_mode.clone(),
            permissions: permissions.clone(),
            permission_denials: permission_denials.clone(),
            usage: usage.clone(),
            busy: *busy,
            detail: detail.clone(),
            session_id: session_id.clone(),
            native_continuity: native_continuity.clone(),
            title: title.clone(),
            error: error.clone(),
            read_only_reason: read_only_reason.clone(),
            exited: *exited,
            has_earlier: *has_earlier,
            has_later: *has_later,
            composer: composer.clone(),
            prompt_suggestion: prompt_suggestion.clone(),
            open_url: open_url.clone(),
            waiting: *waiting,
            plan: plan.clone(),
            ready: *ready,
            queued_messages: queued_messages.clone(),
            queue_removals: queue_removals.clone(),
            history_loading: *history_loading,
            interrupt_mode: interrupt_mode.clone(),
            branch_points: branch_points.clone(),
            forked: forked.clone(),
            send_now: *send_now,
            reasoning_observed_at: reasoning_observed_at.clone(),
            history: *history,
            schedule: schedule.clone(),
            provider_parked: *provider_parked,
            unknown_turn_stopped_by_reader: *unknown_turn_stopped_by_reader,
            compacting: *compacting,
            plan_turn: *plan_turn,
            left_running: left_running.clone(),
            returned_draft: returned_draft.clone(),
            next_permission_mode: next_permission_mode.clone(),
            refused_permission_mode: refused_permission_mode.clone(),
            left_to_do: left_to_do.clone(),
            fork_made: fork_made.clone(),
        }
    }

    fn apply_into(self, target: &mut Snapshot) {
        target.sampled_at = self.sampled_at;
        target.generation = self.generation;
        target.turn_generation = self.turn_generation;
        target.finished_at = self.finished_at;
        target.requests = self.requests;
        target.selected_model = self.selected_model;
        target.reasoning = self.reasoning;
        target.fast_mode = self.fast_mode;
        target.permission_mode = self.permission_mode;
        target.permissions = self.permissions;
        target.permission_denials = self.permission_denials;
        target.usage = self.usage;
        target.busy = self.busy;
        target.detail = self.detail;
        target.session_id = self.session_id;
        target.native_continuity = self.native_continuity;
        target.title = self.title;
        target.error = self.error;
        target.read_only_reason = self.read_only_reason;
        target.exited = self.exited;
        target.has_earlier = self.has_earlier;
        target.has_later = self.has_later;
        target.composer = self.composer;
        target.prompt_suggestion = self.prompt_suggestion;
        target.open_url = self.open_url;
        target.waiting = self.waiting;
        target.plan = self.plan;
        target.ready = self.ready;
        target.queued_messages = self.queued_messages;
        target.queue_removals = self.queue_removals;
        target.history_loading = self.history_loading;
        target.interrupt_mode = self.interrupt_mode;
        target.branch_points = self.branch_points;
        target.forked = self.forked;
        target.send_now = self.send_now;
        target.reasoning_observed_at = self.reasoning_observed_at;
        target.history = self.history;
        target.schedule = self.schedule;
        target.provider_parked = self.provider_parked;
        target.unknown_turn_stopped_by_reader = self.unknown_turn_stopped_by_reader;
        target.compacting = self.compacting;
        target.plan_turn = self.plan_turn;
        target.left_running = self.left_running;
        target.returned_draft = self.returned_draft;
        target.next_permission_mode = self.next_permission_mode;
        target.refused_permission_mode = self.refused_permission_mode;
        target.left_to_do = self.left_to_do;
        target.fork_made = self.fork_made;
    }
}

/// Revision-fenced, section-versioned chat delta.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeanDelta {
    pub base_generation: u64,
    pub dynamic: DynamicFields,
    pub sections: SectionDigests,
    pub capabilities: Option<Capabilities>,
    pub commands: Option<Vec<SlashCommand>>,
    pub skills: Option<Vec<Skill>>,
    pub models: Option<Vec<Model>>,
    pub file_changes: Option<Arc<FileChangesSummary>>,
    pub text_copy_sources: Option<TextCopySources>,
    pub subagents: Option<(Vec<SubagentHeader>, Vec<SubagentSummary>)>,
    pub order: OrderDelta,
    pub changes: Vec<ItemChange>,
    pub focused_child: Option<ChildDelta>,
}

/// Request parameters for `ChatReadLean`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadAsk {
    pub chat_id: crate::model::TerminalId,
    pub after_generation: Option<u64>,
    pub sections: SectionDigests,
    pub focused_subagent: Option<String>,
    pub has_focused_items: bool,
}

/// Reply payload for `ChatReadLean`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReadReply {
    /// Generation unchanged and no unloaded focused subagent was requested.
    Unchanged,
    /// Generation unchanged, delivering the requested focused subagent's items.
    Subagent {
        generation: u64,
        id: String,
        items: Vec<Arc<Item>>,
    },
    /// Section-versioned incremental update against `after_generation`.
    Delta(Box<LeanDelta>),
    /// Full parent snapshot with subagent items stripped except `focused_child`.
    Snapshot {
        snapshot: Box<Snapshot>,
        subagents: Vec<SubagentSummary>,
        sections: SectionDigests,
        focused_child: Option<(String, Vec<Arc<Item>>)>,
    },
}

/// Extracts [`SubagentSummary`] records and strips `items` from all subagents
/// except `keep_subagent` (if any), returning the stripped summaries,
/// [`SectionDigests`], and the kept subagent's items (removed from `snapshot`
/// so `snapshot.subagents` is uniformly empty on the wire).
pub fn strip_snapshot(
    provider: Provider,
    snapshot: &mut Snapshot,
    keep_subagent: Option<&str>,
) -> (
    Vec<SubagentSummary>,
    SectionDigests,
    Option<(String, Vec<Arc<Item>>)>,
) {
    let mut summaries = Vec::with_capacity(snapshot.subagents.len());
    let mut kept = None;
    for agent in &mut snapshot.subagents {
        summaries.push(SubagentSummary::from_subagent(provider, agent));
        let items = std::mem::take(&mut agent.items);
        if keep_subagent.is_some_and(|id| id == agent.id) {
            kept = Some((agent.id.clone(), items));
        }
    }
    let sections = SectionDigests::of(snapshot, &summaries);
    (summaries, sections, kept)
}

/// Installs received summaries and an optional focused subagent's items onto a
/// stripped [`Snapshot`], preserving any already-loaded subagent items from
/// `previous` whose IDs still appear in `snapshot`.
pub fn install_stripped_snapshot(
    snapshot: &mut Snapshot,
    summaries: Vec<SubagentSummary>,
    focused_child: Option<(String, Vec<Arc<Item>>)>,
    previous: Option<&Snapshot>,
) {
    let map: HashMap<String, SubagentSummary> = summaries
        .into_iter()
        .map(|summary| (summary.id.clone(), summary))
        .collect();
    if let Some(previous) = previous {
        let mut carried: HashMap<&str, &Subagent> = previous
            .subagents
            .iter()
            .filter(|agent| !agent.items.is_empty() && !agent.is_live())
            .map(|agent| (agent.id.as_str(), agent))
            .collect();
        for agent in &mut snapshot.subagents {
            if agent.items.is_empty()
                && !agent.is_live()
                && let Some(prev) = carried.remove(agent.id.as_str())
                && previous.subagent_summaries.get(&agent.id) == map.get(&agent.id)
            {
                agent.items = prev.items.clone();
            }
        }
    }
    if let Some((id, items)) = focused_child
        && let Some(agent) = snapshot.subagents.iter_mut().find(|a| a.id == id)
    {
        agent.items = items;
    }
    snapshot.subagent_summaries = Arc::new(map);
}

impl LeanDelta {
    /// Builds a [`LeanDelta`] directly from locked daemon state without cloning
    /// unchanged static sections or unviewed subagent transcripts.
    #[allow(clippy::too_many_arguments)]
    pub fn from_state(
        provider: Provider,
        base_generation: u64,
        state: &Snapshot,
        previous_items: &[Arc<Item>],
        changes: Vec<ItemChange>,
        previous_children: &HashMap<String, Vec<Arc<Item>>>,
        ask: &ReadAsk,
    ) -> Self {
        let summaries: Vec<SubagentSummary> = state
            .subagents
            .iter()
            .map(|agent| SubagentSummary::from_subagent(provider, agent))
            .collect();
        let headers: Vec<SubagentHeader> = state
            .subagents
            .iter()
            .map(SubagentHeader::from_subagent)
            .collect();
        let sections = SectionDigests::from_parts(state, &headers, &summaries);
        let order = OrderDelta::between_items(previous_items, &state.items);
        let focused_child = ask.focused_subagent.as_deref().and_then(|focused| {
            let agent = state.subagents.iter().find(|a| a.id == focused)?;
            if !ask.has_focused_items {
                if agent.items.is_empty() {
                    return None;
                }
                return Some(ChildDelta::Full {
                    id: agent.id.clone(),
                    items: agent.items.clone(),
                });
            }
            let prev = previous_children
                .get(focused)
                .map_or(&[][..], Vec::as_slice);
            let prev_by_id: BTreeMap<&str, &Arc<Item>> =
                prev.iter().map(|item| (item.id.as_str(), item)).collect();
            let child_changes: Vec<ItemChange> = agent
                .items
                .iter()
                .filter(|item| {
                    prev_by_id
                        .get(item.id.as_str())
                        .is_none_or(|old| !Arc::ptr_eq(old, item))
                })
                .map(|item| {
                    ItemChange::between(
                        prev_by_id.get(item.id.as_str()).map(|old| old.as_ref()),
                        item,
                    )
                })
                .collect();
            let child_order = OrderDelta::between_items(prev, &agent.items);
            if child_changes.is_empty() && child_order == OrderDelta::Unchanged {
                None
            } else {
                Some(ChildDelta::Update {
                    id: agent.id.clone(),
                    order: child_order,
                    changes: child_changes,
                })
            }
        });
        Self {
            base_generation,
            dynamic: DynamicFields::from_snapshot(state),
            sections,
            capabilities: (sections.capabilities != ask.sections.capabilities)
                .then(|| state.capabilities.clone()),
            commands: (sections.commands != ask.sections.commands).then(|| state.commands.clone()),
            skills: (sections.skills != ask.sections.skills).then(|| state.skills.clone()),
            models: (sections.models != ask.sections.models).then(|| state.models.clone()),
            file_changes: (sections.file_changes != ask.sections.file_changes)
                .then(|| state.file_changes.clone()),
            text_copy_sources: (sections.text_copy_sources != ask.sections.text_copy_sources)
                .then(|| state.text_copy_sources.clone()),
            subagents: (sections.subagents != ask.sections.subagents)
                .then_some((headers, summaries)),
            order,
            changes,
            focused_child,
        }
    }

    /// Converts a legacy [`Presentation`] (e.g. from a retained actor helper)
    /// into a [`LeanDelta`], omitting unchanged static sections and unviewed
    /// subagent `ChildUpdate`s.
    #[allow(clippy::too_many_arguments)]
    pub fn from_presentation(
        provider: Provider,
        mut presentation: Presentation,
        ask: &ReadAsk,
        cached_summaries: &mut HashMap<String, (SubagentSummary, Option<String>, Option<String>)>,
        cached_order: Option<&[String]>,
        focused_full_items: Option<Vec<Arc<Item>>>,
        fresh_summaries: Option<
            &HashMap<String, (SubagentSummary, Option<String>, Option<String>)>,
        >,
    ) -> Self {
        let mut child_by_id: HashMap<String, ChildUpdate> = presentation
            .children
            .into_iter()
            .map(|child| (child.id.clone(), child))
            .collect();
        let headers: Vec<SubagentHeader> = presentation
            .metadata
            .subagents
            .iter()
            .map(SubagentHeader::from_subagent)
            .collect();
        let mut summaries = Vec::with_capacity(headers.len());
        for header in &headers {
            let (mut summary, prev_first, prev_last) = cached_summaries
                .get(&header.id)
                .cloned()
                .unwrap_or_else(|| {
                    (
                        SubagentSummary {
                            id: header.id.clone(),
                            ..SubagentSummary::default()
                        },
                        None,
                        None,
                    )
                });
            let (next_first, next_last) = if let Some(child) = child_by_id.get(&header.id) {
                let exact = summary.apply_child_update(
                    provider,
                    header.status == ToolStatus::Running,
                    child,
                    Some((prev_first.as_deref(), prev_last.as_deref())),
                );
                if !exact
                    && let Some((fresh, first, last)) =
                        fresh_summaries.and_then(|map| map.get(&header.id))
                {
                    summary = fresh.clone();
                    (first.clone(), last.clone())
                } else {
                    (child.order.first().cloned(), child.order.last().cloned())
                }
            } else {
                (prev_first, prev_last)
            };
            cached_summaries.insert(header.id.clone(), (summary.clone(), next_first, next_last));
            summaries.push(summary);
        }
        let sections = SectionDigests::from_parts(&presentation.metadata, &headers, &summaries);
        let order = match cached_order {
            Some(prev) => {
                let prev_refs: Vec<&str> = prev.iter().map(String::as_str).collect();
                let curr_refs: Vec<&str> = presentation.order.iter().map(String::as_str).collect();
                OrderDelta::between_ids(&prev_refs, &curr_refs)
            }
            None => OrderDelta::Full(presentation.order),
        };
        let focused_child = ask.focused_subagent.as_deref().and_then(|focused| {
            if !ask.has_focused_items {
                let items = focused_full_items?;
                if items.is_empty() {
                    return None;
                }
                return Some(ChildDelta::Full {
                    id: focused.to_owned(),
                    items,
                });
            }
            let child = child_by_id.remove(focused)?;
            Some(ChildDelta::Update {
                id: child.id,
                order: OrderDelta::Full(child.order),
                changes: child.changes,
            })
        });
        let file_changes_unchanged = presentation.file_changes_unchanged
            || sections.file_changes == ask.sections.file_changes;
        let sections = SectionDigests {
            file_changes: if presentation.file_changes_unchanged {
                ask.sections.file_changes
            } else {
                sections.file_changes
            },
            ..sections
        };
        let capabilities = (sections.capabilities != ask.sections.capabilities)
            .then(|| std::mem::take(&mut presentation.metadata.capabilities));
        let commands = (sections.commands != ask.sections.commands)
            .then(|| std::mem::take(&mut presentation.metadata.commands));
        let skills = (sections.skills != ask.sections.skills)
            .then(|| std::mem::take(&mut presentation.metadata.skills));
        let models = (sections.models != ask.sections.models)
            .then(|| std::mem::take(&mut presentation.metadata.models));
        let file_changes = (!file_changes_unchanged)
            .then(|| std::mem::take(&mut presentation.metadata.file_changes));
        let text_copy_sources = (sections.text_copy_sources != ask.sections.text_copy_sources)
            .then(|| std::mem::take(&mut presentation.metadata.text_copy_sources));
        let subagents =
            (sections.subagents != ask.sections.subagents).then_some((headers, summaries));
        Self {
            base_generation: presentation.base_generation,
            dynamic: DynamicFields::from_snapshot(&presentation.metadata),
            sections,
            capabilities,
            commands,
            skills,
            models,
            file_changes,
            text_copy_sources,
            subagents,
            order,
            changes: presentation.changes,
            focused_child,
        }
    }

    /// Applies this delta to `previous`, verifying revision fences and
    /// preserving unchanged sections and cached subagent items.
    pub fn apply(
        self,
        previous: &Snapshot,
        previous_sections: &SectionDigests,
        focused_subagent: Option<&str>,
    ) -> Result<(Snapshot, SectionDigests), &'static str> {
        if self.base_generation != previous.generation
            || self.dynamic.generation <= self.base_generation
        {
            return Err("Transcript revision mismatch");
        }
        let mut next = Snapshot {
            capabilities: match self.capabilities {
                Some(v) => v,
                None if self.sections.capabilities == previous_sections.capabilities => {
                    previous.capabilities.clone()
                }
                None => return Err("Missing capabilities section"),
            },
            commands: match self.commands {
                Some(v) => v,
                None if self.sections.commands == previous_sections.commands => {
                    previous.commands.clone()
                }
                None => return Err("Missing commands section"),
            },
            skills: match self.skills {
                Some(v) => v,
                None if self.sections.skills == previous_sections.skills => previous.skills.clone(),
                None => return Err("Missing skills section"),
            },
            models: match self.models {
                Some(v) => v,
                None if self.sections.models == previous_sections.models => previous.models.clone(),
                None => return Err("Missing models section"),
            },
            file_changes: match self.file_changes {
                Some(v) => v,
                None if self.sections.file_changes == previous_sections.file_changes => {
                    previous.file_changes.clone()
                }
                None => return Err("Missing file_changes section"),
            },
            text_copy_sources: match self.text_copy_sources {
                Some(v) => v,
                None if self.sections.text_copy_sources == previous_sections.text_copy_sources => {
                    previous.text_copy_sources.clone()
                }
                None => return Err("Missing text_copy_sources section"),
            },
            ..Snapshot::default()
        };
        self.dynamic.apply_into(&mut next);
        let order = self.order.into_order(&previous.items);
        next.items = apply_items(&previous.items, order, self.changes)?;

        // Restore or update subagent headers and summaries while carrying
        // forward items for the focused subagent and unchanged settled ones.
        // Live or modified unfocused subagents clear their cached items so
        // focusing them later fetches their latest complete transcript.
        match self.subagents {
            Some((headers, summaries)) => {
                let map: HashMap<String, SubagentSummary> = summaries
                    .into_iter()
                    .map(|summary| (summary.id.clone(), summary))
                    .collect();
                let mut prev_agents: HashMap<&str, &Subagent> = previous
                    .subagents
                    .iter()
                    .map(|agent| (agent.id.as_str(), agent))
                    .collect();
                next.subagents = headers
                    .into_iter()
                    .map(|header| {
                        let keep = prev_agents.remove(header.id.as_str()).filter(|prev| {
                            focused_subagent == Some(header.id.as_str())
                                || (!prev.is_live()
                                    && !matches!(
                                        header.status,
                                        ToolStatus::Running | ToolStatus::Waiting
                                    )
                                    && previous.subagent_summaries.get(&header.id)
                                        == map.get(&header.id))
                        });
                        let carried = keep.map(|prev| prev.items.clone()).unwrap_or_default();
                        header.into_subagent(carried)
                    })
                    .collect();
                next.subagent_summaries = Arc::new(map);
            }
            None => {
                if self.sections.subagents != previous_sections.subagents {
                    return Err("Missing subagents section");
                }
                next.subagents = previous
                    .subagents
                    .iter()
                    .map(|agent| {
                        let mut cloned = agent.clone();
                        if focused_subagent != Some(agent.id.as_str()) && agent.is_live() {
                            cloned.items.clear();
                        }
                        cloned
                    })
                    .collect();
                next.subagent_summaries = previous.subagent_summaries.clone();
            }
        }

        if let Some(child_delta) = self.focused_child {
            match child_delta {
                ChildDelta::Full { id, items } => {
                    if let Some(agent) = next.subagents.iter_mut().find(|a| a.id == id) {
                        agent.items = items;
                    }
                }
                ChildDelta::Update { id, order, changes } => {
                    let prev_items = previous
                        .subagents
                        .iter()
                        .find(|a| a.id == id)
                        .map_or(&[][..], |a| a.items.as_slice());
                    let resolved_order = order.into_order(prev_items);
                    let updated = apply_items(prev_items, resolved_order, changes)?;
                    if let Some(agent) = next.subagents.iter_mut().find(|a| a.id == id) {
                        agent.items = updated;
                    }
                }
            }
        }

        Ok((next, self.sections))
    }

    /// Applies metadata-only fields for hidden control subscribers without
    /// requiring parent or child transcript bodies to be resident.
    #[cfg(any(
        feature = "ui",
        all(any(test, feature = "test-support"), feature = "host")
    ))]
    pub(crate) fn metadata_for(
        mut self,
        previous: &Snapshot,
        previous_sections: &SectionDigests,
    ) -> Result<(Snapshot, SectionDigests), &'static str> {
        self.order = OrderDelta::Full(Vec::new());
        self.changes.clear();
        self.focused_child = None;
        let mut prev_meta = previous.clone();
        prev_meta.items.clear();
        for agent in &mut prev_meta.subagents {
            agent.items.clear();
        }
        let (mut next, sections) = self.apply(&prev_meta, previous_sections, None)?;
        next.items.clear();
        for agent in &mut next.subagents {
            agent.items.clear();
        }
        Ok((next, sections))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{Item, ItemContent, Phase, Role, Skill, SlashCommand, Subagent, ToolStatus};

    fn text_item(id: &str, text: &str, at: u64) -> Arc<Item> {
        Arc::new(Item {
            id: id.into(),
            role: Role::Assistant,
            started_at: Some(at),
            at: Some(at),
            content: ItemContent::Text {
                text: text.into(),
                thinking: false,
                phase: Phase::Final,
            },
        })
    }

    fn heavy_snapshot() -> Snapshot {
        let mut snapshot = Snapshot {
            generation: 10,
            busy: true,
            detail: "Working".into(),
            commands: (0..40)
                .map(|i| SlashCommand {
                    name: format!("command-{i}"),
                    description: "A detailed slash command description repeated every tick".into(),
                })
                .collect(),
            skills: (0..30)
                .map(|i| Skill {
                    name: format!("skill-{i}"),
                    description: "A detailed skill description repeated every tick".into(),
                    invocation: format!("/skill-{i}"),
                })
                .collect(),
            items: (0..128)
                .map(|i| text_item(&format!("parent-item-{i:04}"), "parent prose", 1000 + i))
                .collect(),
            ..Snapshot::default()
        };
        for c in 0..32 {
            let items: Vec<Arc<Item>> = (0..32)
                .map(|j| {
                    text_item(
                        &format!("child-{c:02}-item-{j:03}"),
                        &"x".repeat(1024),
                        2000 + c * 100 + j,
                    )
                })
                .collect();
            snapshot.subagents.push(Subagent {
                id: format!("sub-{c:02}"),
                kind: "Explore".into(),
                description: format!("Subagent task {c}"),
                status: if c == 31 {
                    ToolStatus::Running
                } else {
                    ToolStatus::Succeeded
                },
                model: Some("claude-sonnet".into()),
                waiting: false,
                detail: String::new(),
                background: false,
                items,
            });
        }
        snapshot
    }

    #[test]
    fn strip_snapshot_drops_megabytes_of_subagents_while_preserving_summaries() {
        let full = heavy_snapshot();
        let full_bytes = postcard::to_stdvec(&full).unwrap().len();
        let mut stripped = full.clone();
        let (summaries, _sections, kept) = strip_snapshot(Provider::Claude, &mut stripped, None);
        assert!(kept.is_none());
        let lean_bytes = postcard::to_stdvec(&(&stripped, &summaries)).unwrap().len();
        eprintln!(
            "[lean-measure] attach: full={full_bytes} B -> lean={lean_bytes} B ({:.1}x reduction)",
            full_bytes as f64 / lean_bytes as f64
        );
        assert!(
            full_bytes > 1_000_000,
            "fixture should exceed 1 MB, got {full_bytes}"
        );
        assert!(
            lean_bytes < 50_000,
            "lean attach should omit subagent transcripts, got {lean_bytes} vs {full_bytes}"
        );
        install_stripped_snapshot(&mut stripped, summaries, None, None);
        for (orig, lazy) in full.subagents.iter().zip(stripped.subagents.iter()) {
            assert!(lazy.items.is_empty());
            assert!(stripped.subagent_has_items(lazy));
            assert_eq!(
                stripped.subagent_started_at(lazy),
                orig.items.first().and_then(|i| i.started_at)
            );
            assert_eq!(
                stripped.subagent_last_at(lazy),
                orig.items.last().and_then(|i| i.at)
            );
            if orig.is_running() {
                assert_eq!(stripped.subagent_running_activity(lazy), "Responding");
            }
        }
    }

    #[test]
    fn lean_delta_is_tiny_and_round_trips_streaming_append() {
        let base_full = heavy_snapshot();
        let mut base = base_full.clone();
        let (summaries, sections, _) = strip_snapshot(Provider::Claude, &mut base, None);
        install_stripped_snapshot(&mut base, summaries, None, None);

        let mut next = base_full.clone();
        next.generation = 11;
        let last = next.items.last_mut().unwrap();
        let mut appended = (**last).clone();
        if let ItemContent::Text { text, .. } = &mut appended.content {
            text.push_str(" plus a few streamed words");
        }
        *last = Arc::new(appended);

        let change = ItemChange::between(
            Some(base_full.items.last().unwrap().as_ref()),
            next.items.last().unwrap().as_ref(),
        );
        let prev_children: HashMap<String, Vec<Arc<Item>>> = base_full
            .subagents
            .iter()
            .map(|a| (a.id.clone(), a.items.clone()))
            .collect();
        let ask = ReadAsk {
            chat_id: crate::model::TerminalId::new(),
            after_generation: Some(10),
            sections,
            focused_subagent: None,
            has_focused_items: false,
        };
        let delta = LeanDelta::from_state(
            Provider::Claude,
            10,
            &next,
            &base_full.items,
            vec![change.clone()],
            &prev_children,
            &ask,
        );
        assert_eq!(delta.order, OrderDelta::Unchanged);
        assert!(delta.commands.is_none());
        assert!(delta.skills.is_none());
        assert!(delta.models.is_none());
        assert!(delta.subagents.is_none());
        assert!(delta.focused_child.is_none());

        let delta_bytes = postcard::to_stdvec(&delta).unwrap().len();
        // Compare against legacy Presentation carrying metadata + order + 32 children orders.
        let mut legacy_meta = next.clone();
        legacy_meta.items.clear();
        for a in &mut legacy_meta.subagents {
            a.items.clear();
        }
        let legacy = Presentation {
            base_generation: 10,
            file_changes_unchanged: true,
            metadata: legacy_meta,
            order: next.items.iter().map(|i| i.id.clone()).collect(),
            changes: vec![change],
            children: next
                .subagents
                .iter()
                .map(|a| ChildUpdate {
                    id: a.id.clone(),
                    order: a.items.iter().map(|i| i.id.clone()).collect(),
                    changes: Vec::new(),
                })
                .collect(),
        };
        let legacy_bytes = postcard::to_stdvec(&legacy).unwrap().len();
        eprintln!(
            "[lean-measure] streaming delta: legacy={legacy_bytes} B -> lean={delta_bytes} B ({:.1}x reduction)",
            legacy_bytes as f64 / delta_bytes as f64
        );
        assert!(
            legacy_bytes > 25_000,
            "legacy presentation should be >25 KB, got {legacy_bytes}"
        );
        assert!(
            delta_bytes < 512,
            "lean delta should be <512 B, got {delta_bytes} vs legacy {legacy_bytes}"
        );

        let (applied, applied_sections) = delta.apply(&base, &sections, None).unwrap();
        assert_eq!(applied.generation, 11);
        assert_eq!(applied_sections, sections);
        assert_eq!(applied.commands, base.commands);
        assert_eq!(applied.skills, base.skills);
        assert_eq!(applied.items, next.items);
        // Unchanged items keep exact Arc sharing.
        assert!(Arc::ptr_eq(&applied.items[0], &base.items[0]));
    }

    #[test]
    fn unfocused_live_subagent_drops_stale_items_while_settled_subagent_stays_cached() {
        let base_full = heavy_snapshot();
        let mut base = base_full.clone();
        let (summaries, sections, _) = strip_snapshot(Provider::Claude, &mut base, None);
        install_stripped_snapshot(&mut base, summaries, None, None);
        // Simulate user having loaded both settled sub-00 and live sub-31.
        base.subagents[0].items = base_full.subagents[0].items.clone();
        base.subagents[31].items = base_full.subagents[31].items.clone();

        let mut next = base_full.clone();
        next.generation = 11;
        next.subagents[31]
            .items
            .push(text_item("child-31-item-999", "new output", 9999));
        next.subagents[31].status = ToolStatus::Succeeded;

        let prev_children: HashMap<String, Vec<Arc<Item>>> = base_full
            .subagents
            .iter()
            .map(|a| (a.id.clone(), a.items.clone()))
            .collect();
        let ask = ReadAsk {
            chat_id: crate::model::TerminalId::new(),
            after_generation: Some(10),
            sections,
            focused_subagent: None,
            has_focused_items: false,
        };
        let delta = LeanDelta::from_state(
            Provider::Claude,
            10,
            &next,
            &base_full.items,
            Vec::new(),
            &prev_children,
            &ask,
        );
        let (applied, _) = delta.apply(&base, &sections, None).unwrap();
        assert_eq!(
            applied.subagents[0].items.len(),
            base_full.subagents[0].items.len(),
            "settled unchanged subagent stays cached across deltas"
        );
        assert!(
            applied.subagents[31].items.is_empty(),
            "subagent that changed while unfocused drops stale cached items so re-focus fetches fresh"
        );
    }
}
