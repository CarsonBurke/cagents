//! Per-turn and whole-transcript descriptor caching for the main chat pane.
//!
//! `Runtime::view` runs on every frame for every mounted chat pane, even while
//! the pane is idle or while only the newest answer streams. Recomputing every
//! turn's row descriptors, fingerprints, height estimates and alias vectors on
//! every frame costs O(N_turns) per frame per pane and forces `virtualized::Column`
//! to rescan every descriptor on layout.
//!
//! [`TranscriptMemo`] caches:
//! 1. The complete flat `Rc<Vec<virtualized::Descriptor>>` and its monotonic
//!    [`virtualized::DescriptorStamp`] so idle frames hit an O(1) fast path in
//!    both `view()` and `virtualized::Column::layout()`.
//! 2. Per-turn [`TurnMemoEntry`] descriptors so streaming into the active tail
//!    turn (or toggling a single turn's disclosure/copy/find state) recomputes
//!    only the affected turn(s) and patches the flat table in place when shape
//!    is preserved.

use super::*;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Weak;

/// Pending targeted invalidations recorded by `Runtime` mutators so streaming
/// and disclosure edits touch only the affected turn(s).
#[derive(Default)]
pub(in crate::app::chat_ui) struct DirtyTranscript {
    all: bool,
    items: Vec<usize>,
    turns: Vec<String>,
}

impl DirtyTranscript {
    pub(in crate::app::chat_ui) fn mark_all(&mut self) {
        self.all = true;
        self.items.clear();
        self.turns.clear();
    }

    pub(in crate::app::chat_ui) fn mark_item(&mut self, index: usize) {
        if !self.all {
            self.items.push(index);
        }
    }

    pub(in crate::app::chat_ui) fn mark_turn(&mut self, key: String) {
        if !self.all {
            self.turns.push(key);
        }
    }

    fn take(&mut self) -> Self {
        std::mem::take(self)
    }
}

const EARLIER_HISTORY_KEY: u64 = 0x6561_726c_6965_7200;
const EMPTY_STATE_KEY: u64 = 0x656d_7074_7973_7400;
const CLOSING_CAPTION_KEY: u64 = 0x636c_6f73_696e_6700;
const CLOSING_ACTIVITY_KEY: u64 = 0x636c_6f73_696e_6701;

fn history_space(
    key: u64,
    height: f32,
    notice: Option<HistoryNotice>,
    theme_key: u64,
    target: Target,
) -> LogicalRowSpec {
    let mut revision = crate::fingerprint::hasher();
    (theme_key, target, height.to_bits(), &notice).hash(&mut revision);
    LogicalRowSpec {
        key,
        revision: revision.finish(),
        estimate: height,
        aliases: Rc::from([]),
        rhythm: Some(Rhythm::Opening),
        footer: 0.0,
        build: RowBuild::HistorySpace { height, notice },
    }
}

/// How the shared virtual column builder constructs a row's widget tree once
/// that row enters the viewport.
#[derive(Clone)]
pub(super) enum RowBuild {
    Space,
    HistorySpace {
        height: f32,
        notice: Option<HistoryNotice>,
    },
    EarlierHistory {
        paging_earlier: bool,
        disabled: bool,
    },
    EmptyState {
        page: super::saved_view::EmptyPage,
    },
    Notice {
        incident_index: usize,
        anchor: iced::advanced::widget::Id,
    },
    TurnPart {
        turn_index: usize,
        part: TurnPart,
    },
    EmptyTurn,
    UnknownOutcome,
    Unanswered,
    CutOff,
    UnexplainedFailure,
    ClosingCaption {
        caption: String,
        full: String,
        /// The inline `"runs again …"` clause when the chat runs again by
        /// itself, mounted as a quiet button opening the Scheduled section.
        again: Option<String>,
    },
    Queued,
    LocalUnconfirmed(usize),
    LocalAccepted(usize),
    LocalUnsent(usize),
    SentAhead(usize),
    ClosingActivity,
}

/// Shared descriptor table, parallel row builders and monotonic column stamp
/// returned to `Runtime::view` for the main transcript.
pub(super) struct TranscriptBuild {
    pub(super) descriptors: Rc<Vec<virtualized::Descriptor>>,
    pub(super) builds: Rc<Vec<RowBuild>>,
    pub(super) stamp: virtualized::DescriptorStamp,
}

#[derive(Clone, PartialEq, Eq)]
struct GlobalKey {
    target: Target,
    dark: bool,
    syntax_theme: crate::settings::SyntaxTheme,
    prose_inks: u64,
    content_width_bits: u32,
    tool_groups_expanded: bool,
    failure_revision: u64,
    failure_expanded_hash: u64,
    working_dir_hash: u64,
    provider_compacting: bool,
    edits_messages: bool,
    has_incidents: bool,
    reset_controls_hash: Option<u64>,
    notice_context_hash: u64,
    schedule_stops_hash: u64,
}

#[derive(Clone, PartialEq, Eq)]
struct PrefixKey {
    unloaded_before_bits: u32,
    has_earlier: bool,
    paging_earlier: bool,
    paging_disabled: bool,
    history_notice: Option<HistoryNotice>,
    empty_state: Option<super::saved_view::EmptyPage>,
    /// `(incident_index, key_hash, revision, card)` for unanchored notices.
    unanchored: Vec<(usize, u64, u64, bool)>,
}

#[derive(Clone, PartialEq, Eq)]
struct SuffixKey {
    unknown_outcome: Option<(
        bool,
        bool,
        Option<String>,
        Option<(String, String)>,
        Option<String>,
    )>,
    /// What became of the last message, whether the composer leaves room to
    /// send it on, and whether its sign-in was seen to work again.
    unanswered: Option<(unanswered::Unanswered, bool, bool)>,
    /// A reply that failed without saying why, whether the composer leaves
    /// room to try it again, and when it stopped.
    unexplained_failure: Option<(failed_reply::FailedReply, bool, Option<String>)>,
    /// How the chat was cut off, and whether the composer leaves room to have
    /// the agent go on, and when the chat runs again by itself.
    cut_off: Option<(cut_off::CutOff, bool, bool, Option<String>)>,
    /// Whether what the person pressed about one that waits to go on is yet to
    /// be answered, and why it was refused.
    cut_off_press: Option<(bool, Option<String>)>,
    closing_caption: Option<(TurnOutcome, String, String, Option<String>, Option<u64>)>,
    unloaded_after_bits: u32,
    history_notice: Option<HistoryNotice>,
    queued_hash: Option<u64>,
    local_unconfirmed: usize,
    local_accepted: usize,
    local_unsent: usize,
    sent_ahead: usize,
    local_prompts_hash: u64,
    closing_activity: Option<(TurnStateGlyph, String, u64)>,
}

/// Tracks the allocation identity of an `Arc<T>` without keeping its payload
/// alive after replacement. Holding a `Weak<T>` prevents the `ArcInner` slot
/// from being freed and reused at the same address while `self` lives, so
/// [`Self::matches`] is immune to ABA reuse with zero atomic RMWs on hit.
struct WeakArcIdentity<T>(Option<Weak<T>>);

impl<T> Default for WeakArcIdentity<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> WeakArcIdentity<T> {
    fn matches(&self, current: &Arc<T>) -> bool {
        self.0.as_ref().is_some_and(|weak| {
            std::ptr::eq(weak.as_ptr(), Arc::as_ptr(current)) && weak.strong_count() > 0
        })
    }

    fn record(&mut self, current: &Arc<T>) {
        if !self.matches(current) {
            self.0 = Some(Arc::downgrade(current));
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct TranscriptKey {
    global: GlobalKey,
    prefix: PrefixKey,
    suffix: SuffixKey,
    turns_stamp: revised::Stamp,
    cache_stamp: revised::Stamp,
    presentation_revision: u64,
    expanded_stamp: revised::Stamp,
    opened_stamp: revised::Stamp,
    kept_previews_stamp: revised::Stamp,
    edits_unfolded_stamp: revised::Stamp,
    unfolded_stamp: revised::Stamp,
    row_expansions_stamp: revised::Stamp,
    row_unfolded_stamp: revised::Stamp,
    find_expanded_rows_stamp: revised::Stamp,
    find_unfolded_rows_stamp: revised::Stamp,
    find_state: Option<(u64, u64, revised::Stamp)>,
    copy_feedback_hash: Option<u64>,
    preview_request_hash: Option<u64>,
    figures_version: u64,
    page_previews_version: u64,
    edit_previews_version: u64,
    model_catalogs_version: u64,
    closing_answer_hash: Option<u64>,
    live_tail: (bool, Option<u64>),
    strip_global: (
        bool,
        bool,
        bool,
        Option<crate::sidebar::AttentionState>,
        Vec<String>,
        usize,
    ),
}

#[derive(Clone)]
struct LogicalRowSpec {
    key: u64,
    revision: u64,
    estimate: f32,
    aliases: Rc<[iced::advanced::widget::Id]>,
    rhythm: Option<Rhythm>,
    footer: f32,
    build: RowBuild,
}

#[derive(Clone)]
struct TurnMemoEntry {
    key: String,
    turn_hash: u64,
    rows: Vec<LogicalRowSpec>,
    items: Vec<usize>,
    has_running_glyph: bool,
    has_coordinating: bool,
    has_delivery_agent: bool,
    has_figures: bool,
    has_page_previews: bool,
    has_edits: bool,
    has_thinking: bool,
    ends_with_answer: bool,
    has_notices: bool,
    had_copy_feedback: bool,
    had_preview_request: bool,
    flat_range: Range<usize>,
    in_rhythm: Option<Rhythm>,
    in_footer: f32,
    out_rhythm: Option<Rhythm>,
    out_footer: f32,
}

/// Cached descriptor table and per-turn entries for one conversation's main
/// transcript.
pub(in crate::app::chat_ui) struct TranscriptMemo {
    key: Option<TranscriptKey>,
    snapshot_id: WeakArcIdentity<Snapshot>,
    prose_layout_id: WeakArcIdentity<logical_prose::Layout>,
    prose_layout_had_continuations: bool,
    agent_addresses_id: WeakArcIdentity<BTreeMap<String, String>>,
    activity_id: WeakArcIdentity<crate::app::chat_activity::Listing>,
    global: Option<GlobalKey>,
    turns: Vec<TurnMemoEntry>,
    item_to_turns: HashMap<usize, Vec<usize>>,
    turn_by_key: HashMap<String, usize>,
    prefix_rows: Vec<LogicalRowSpec>,
    prefix_len: usize,
    prefix_out: (Option<Rhythm>, f32),
    suffix_start: usize,
    descriptors: Rc<Vec<virtualized::Descriptor>>,
    builds: Rc<Vec<RowBuild>>,
    stamp: virtualized::DescriptorStamp,
    last_closing_answer: Option<String>,
    last_subagents_fp: u64,
    last_find_matched: Vec<usize>,
    #[cfg(test)]
    pub(in crate::app::chat_ui) turn_rebuilds: usize,
    #[cfg(test)]
    pub(in crate::app::chat_ui) fast_hits: usize,
}

impl Default for TranscriptMemo {
    fn default() -> Self {
        Self {
            key: None,
            snapshot_id: WeakArcIdentity::default(),
            prose_layout_id: WeakArcIdentity::default(),
            prose_layout_had_continuations: false,
            agent_addresses_id: WeakArcIdentity::default(),
            activity_id: WeakArcIdentity::default(),
            global: None,
            turns: Vec::new(),
            item_to_turns: HashMap::new(),
            turn_by_key: HashMap::new(),
            prefix_rows: Vec::new(),
            prefix_len: 0,
            prefix_out: (None, 0.0),
            suffix_start: 0,
            descriptors: Rc::new(Vec::new()),
            builds: Rc::new(Vec::new()),
            stamp: virtualized::DescriptorStamp::fresh(),
            last_closing_answer: None,
            last_subagents_fp: 0,
            last_find_matched: Vec::new(),
            #[cfg(test)]
            turn_rebuilds: 0,
            #[cfg(test)]
            fast_hits: 0,
        }
    }
}

impl TranscriptMemo {
    fn rebuild_indices(&mut self) {
        self.item_to_turns.clear();
        self.turn_by_key.clear();
        self.turn_by_key.reserve(self.turns.len());
        for (turn_index, entry) in self.turns.iter().enumerate() {
            self.turn_by_key.insert(entry.key.clone(), turn_index);
            for &item_index in &entry.items {
                let list = self.item_to_turns.entry(item_index).or_default();
                if list.last() != Some(&turn_index) {
                    list.push(turn_index);
                }
            }
        }
    }

    /// Emits `specs` with rhythm-derived spacer rows into `descriptors`/`builds`,
    /// advancing `(last_rhythm, trailing_footer)`.
    fn emit_specs(
        specs: &[LogicalRowSpec],
        descriptors: &mut Vec<virtualized::Descriptor>,
        builds: &mut Vec<RowBuild>,
        last_rhythm: &mut Option<Rhythm>,
        trailing_footer: &mut f32,
    ) {
        for spec in specs {
            if let (Some(last), Some(next)) = (*last_rhythm, spec.rhythm) {
                let gap = (last.gap(next) - *trailing_footer).max(0.0);
                if gap > 0.0 {
                    let key = match spec.key {
                        0 => descriptors.len() as u64,
                        key => key.rotate_left(1) ^ GAP_KEY,
                    };
                    descriptors.push(virtualized::Descriptor {
                        key,
                        revision: u64::from(gap.to_bits()),
                        estimate: gap,
                        aliases: Rc::from([]),
                        anchor: false,
                        logical: None,
                        descendants: virtualized::LogicalRanges::default(),
                        space: true,
                    });
                    builds.push(RowBuild::Space);
                }
            }
            let index = descriptors.len();
            let key = if spec.key == 0 {
                index as u64
            } else {
                spec.key
            };
            descriptors.push(virtualized::Descriptor {
                key,
                revision: spec.revision,
                estimate: spec.estimate,
                aliases: Rc::clone(&spec.aliases),
                anchor: false,
                logical: None,
                descendants: virtualized::LogicalRanges::default(),
                space: false,
            });
            builds.push(spec.build.clone());
            if spec.rhythm.is_some() {
                *last_rhythm = spec.rhythm;
                *trailing_footer = spec.footer;
            }
        }
    }
}

fn hash_value<T: Hash + ?Sized>(value: &T) -> u64 {
    let mut hasher = crate::fingerprint::hasher();
    value.hash(&mut hasher);
    hasher.finish()
}

impl Runtime {
    /// Nothing has been said here yet, and nothing has gone wrong. A request
    /// may stand for the only step so far, and is something said.
    pub(in crate::app::chat_ui) fn nothing_said(&self) -> bool {
        self.turns.is_empty()
            && self.snapshot.requests.is_empty()
            && self.local_prompt().is_none()
            && !self.closed_elsewhere
            && !self.failure_ui.incidents.iter().any(unanchored_incident)
    }
}

fn unanchored_incident(incident: &failure::Incident) -> bool {
    !incident.active_recovery && incident.child_scope.is_none() && incident.anchor.is_none()
}

/// Scratch builder for one turn's logical rows before freezing aliases into
/// shared `Rc<[Id]>` slices.
struct DraftRow {
    key: u64,
    revision: u64,
    estimate: f32,
    aliases: Vec<iced::advanced::widget::Id>,
    rhythm: Option<Rhythm>,
    footer: f32,
    build: RowBuild,
}

impl Runtime {
    fn subagents_fingerprint(&self) -> u64 {
        let mut hasher = crate::fingerprint::hasher();
        for agent in &self.snapshot.subagents {
            (&agent.id, &agent.kind, &agent.description, &agent.model).hash(&mut hasher);
            self.hash_agent_state(agent, &mut hasher);
        }
        for child in &self.activity.children {
            (child.agent, &child.name, &child.task).hash(&mut hasher);
        }
        Arc::as_ptr(&self.agent_addresses).hash(&mut hasher);
        hasher.finish()
    }

    fn notice_spec(
        &self,
        incident_index: usize,
        incident: &failure::Incident,
        reset_controls: Option<&crate::app::account_ui::resets::Controls>,
    ) -> (LogicalRowSpec, bool) {
        let anchor = self.find_anchor(&format!("failure:{}", incident.key));
        let (_, card) = self.failure_notice(incident, reset_controls);
        let open = self.failure_ui.expanded.contains(&incident.key);
        let mut key = crate::fingerprint::hasher();
        ("notice", &incident.key).hash(&mut key);
        let mut revision = crate::fingerprint::hasher();
        let failure_copy_feedback = self.copy_feedback.as_ref().and_then(|feedback| {
            matches!(&feedback.key, text_copy::CopyKey::Failure(key) if key == &incident.key)
                .then_some(feedback.refusal.as_deref())
        });
        (
            self.failure_ui.revision,
            open,
            card,
            failure_copy_feedback,
            self.start_blocked.as_ref().map(std::mem::discriminant),
            std::mem::discriminant(&self.update_wait),
            self.is_draft(),
            self.limit_words_key(std::iter::once(incident)),
            reset_controls.map(crate::app::account_ui::resets::Controls::fingerprint),
        )
            .hash(&mut revision);
        if let Some(failed) = self.failed_reply_of(incident) {
            (failed, self.failed_reply_key()).hash(&mut revision);
        }
        let estimate = match (card, open) {
            (true, _) => 120.0,
            (false, true) => 140.0,
            (false, false) => timeline_row(),
        };
        let spec = LogicalRowSpec {
            key: key.finish(),
            revision: revision.finish(),
            estimate,
            aliases: Rc::from([anchor.clone()]),
            rhythm: Some(if card { Rhythm::Opening } else { Rhythm::Line }),
            footer: 0.0,
            build: RowBuild::Notice {
                incident_index,
                anchor,
            },
        };
        (spec, card)
    }

    fn describe_turn(
        &self,
        turn_index: usize,
        turn: &turn::Turn,
        content_width: f32,
        settings: markdown::Settings,
        dark: bool,
        reset_controls: Option<&crate::app::account_ui::resets::Controls>,
    ) -> TurnMemoEntry {
        let placed = self.placed_turn_notices(turn);
        let has_notices = !placed.is_empty();
        let mut draft: Vec<DraftRow> = Vec::with_capacity(turn.prompt.len() + turn.prose.len() + 2);
        let push_notices = |draft: &mut Vec<DraftRow>, before: usize| {
            for (_, incident) in placed.iter().filter(|(rows, _)| *rows == before) {
                if let Some(incident_index) = self
                    .failure_ui
                    .incidents
                    .iter()
                    .position(|candidate| candidate.key == incident.key)
                {
                    let (spec, _) = self.notice_spec(incident_index, incident, reset_controls);
                    draft.push(DraftRow {
                        key: spec.key,
                        revision: spec.revision,
                        estimate: spec.estimate,
                        aliases: spec.aliases.to_vec(),
                        rhythm: spec.rhythm,
                        footer: spec.footer,
                        build: spec.build,
                    });
                }
            }
        };

        let items = &self.snapshot.items;
        let mut common = self.turn_common_hasher(turn, dark);
        prose::appearance(&settings).hash(&mut common);
        let mut leading = Vec::with_capacity(2);
        leading.push(self.find_anchor(&turn.key));
        let mut rows = 0usize;

        let mut touched_items: Vec<usize> =
            Vec::with_capacity(turn.prompt.len() + turn.steps.len() + turn.prose.len());
        touched_items.extend_from_slice(&turn.prompt);
        touched_items.extend(turn.steps.iter().map(|placed| placed.index));
        touched_items.extend(turn.prose.iter().map(|placed| placed.index));
        for &(_, report_idx) in &turn.reports {
            touched_items.push(report_idx);
        }

        let has_running_glyph = turn.glyph() == Some(chat::ToolStatus::Running.into());
        let mut has_coordinating = false;
        let mut has_delivery_agent = false;
        let mut has_figures = false;
        let mut has_page_previews = false;
        let mut has_edits = false;
        let mut has_thinking = false;
        let mut had_copy_feedback = false;
        let mut had_preview_request = false;

        let mut inspect_item =
            |index: usize, slot: Option<turn::Slot>, cached: Option<&CachedItem>| {
                let Some(item) = items.get(index) else {
                    return;
                };
                if slot == Some(turn::Slot::Thinking) {
                    has_thinking = true;
                }
                if self.row_copy_feedback(item).is_some() {
                    had_copy_feedback = true;
                }
                if self.preview_requested(item) {
                    had_preview_request = true;
                }
                if let Some(cached) = cached {
                    if cached.shows_figures() {
                        has_figures = true;
                    }
                    if let Some(coordinated) = cached.coordination.as_ref() {
                        has_coordinating = true;
                        if coordinated.shown_pages().next().is_some() {
                            has_page_previews = true;
                        }
                    }
                }
                if let ItemContent::Delivery { from, sender, .. } = &item.content
                    && from.is_empty()
                    && !sender.is_empty()
                {
                    has_delivery_agent = true;
                }
            };

        self.for_each_turn_part(turn, |placement| {
            let (part, cached) = match placement {
                Placement::Unplaced(item) | Placement::Folded(item) => {
                    let id = scroll::item_id(&item.id);
                    match rows {
                        0 => leading.push(id),
                        _ => {
                            if let Some(last) = draft.last_mut() {
                                last.aliases.push(id);
                            }
                        }
                    }
                    return;
                }
                Placement::Row(part, cached) => (part, cached),
            };
            let key = self.turn_row_key(turn, part);
            let mut aliases = match rows {
                0 => std::mem::take(&mut leading),
                _ => Vec::with_capacity(1),
            };
            let (item, footer) = match part {
                TurnPart::Steps => {
                    aliases.reserve(turn.steps.len());
                    for placed in &turn.steps {
                        if let Some(item) = items.get(placed.index)
                            && !turn::is_carded_edit(item)
                        {
                            aliases.push(scroll::item_id(&item.id));
                            let step_cached =
                                self.cache.get(row_cache_key(&self.parent_cache_keys, item));
                            // A running or failed change draws its cards here.
                            if step_cached.is_some_and(|cached| !cached.edits.is_empty()) {
                                has_edits = true;
                            }
                            inspect_item(placed.index, Some(placed.slot), step_cached);
                        }
                    }
                    (None, 0.0)
                }
                TurnPart::Edits => {
                    has_edits = true;
                    for placed in &turn.steps {
                        if let Some(item) = items.get(placed.index)
                            && turn::is_carded_edit(item)
                        {
                            aliases.push(scroll::item_id(&item.id));
                            let step_cached =
                                self.cache.get(row_cache_key(&self.parent_cache_keys, item));
                            inspect_item(placed.index, Some(placed.slot), step_cached);
                        }
                    }
                    (None, 0.0)
                }
                TurnPart::Prompt(index) => {
                    let item = &items[index];
                    aliases.push(scroll::item_id(&item.id));
                    inspect_item(index, None, cached);
                    let footer = match item.content {
                        ItemContent::Delivery { .. } if !self.delivery_carries_actions(item) => 0.0,
                        _ => MESSAGE_ACTION_FOOTER,
                    };
                    (Some(item), footer)
                }
                TurnPart::Card(prose) | TurnPart::Prose(prose) => {
                    let placed = &turn.prose[prose];
                    let item = &items[placed.index];
                    aliases.push(scroll::item_id(&item.id));
                    inspect_item(placed.index, Some(placed.slot), cached);
                    let footer = match (part, cached) {
                        (TurnPart::Prose(_), Some(cached)) => {
                            self.prose_action_footer(item, cached, placed.slot)
                        }
                        _ => 0.0,
                    };
                    (Some(item), footer)
                }
                TurnPart::Worked => (None, 0.0),
                TurnPart::Gallery { .. } => {
                    for index in Self::turn_gallery_indices(turn, part) {
                        if let Some(item) = items.get(index) {
                            aliases.push(scroll::item_id(&item.id));
                            let pic_cached =
                                self.cache.get(row_cache_key(&self.parent_cache_keys, item));
                            inspect_item(index, None, pic_cached);
                        }
                    }
                    (None, 0.0)
                }
                TurnPart::AttachedFiles { .. } => {
                    for &index in Self::turn_attached_file_indices(turn, part) {
                        if let Some(item) = items.get(index) {
                            aliases.push(scroll::item_id(&item.id));
                            let file_cached =
                                self.cache.get(row_cache_key(&self.parent_cache_keys, item));
                            inspect_item(index, None, file_cached);
                        }
                    }
                    (None, 0.0)
                }
            };
            let rhythm = match part {
                TurnPart::Prompt(index)
                    if matches!(items[index].content, ItemContent::Delivery { .. }) =>
                {
                    if step::is_compaction_notice(&items[index].content) {
                        Rhythm::Block
                    } else {
                        Rhythm::Line
                    }
                }
                _ if rows == 0 && self.prompt_shown(turn) => Rhythm::Opening,
                TurnPart::Prompt(_) => Rhythm::Opening,
                TurnPart::Steps | TurnPart::Worked | TurnPart::Card(_) => Rhythm::Line,
                TurnPart::Gallery { .. } | TurnPart::AttachedFiles { .. } | TurnPart::Edits => {
                    Rhythm::Block
                }
                TurnPart::Prose(prose) => self.placed_rhythm(&turn.prose[prose]),
            };
            let estimate = match (part, item) {
                (TurnPart::Gallery { .. }, _) => self.gallery_estimate(turn, part, content_width),
                (TurnPart::AttachedFiles { .. }, _) => {
                    self.attached_files_estimate(turn, part, content_width)
                }
                (TurnPart::Edits, _) => self.turn_edits_estimate(turn),
                (TurnPart::Worked, _) => timeline_row(),
                (TurnPart::Card(_), Some(_)) => coordination::card_estimate(cached),
                (TurnPart::Prose(_), Some(item)) if rhythm != Rhythm::Line => {
                    let fallback = row_estimate(item, rhythm, 0.0, content_width);
                    let drawn = cached
                        .and_then(|cached| cached.document.as_ref())
                        .map_or(fallback, |document| {
                            document.stats(&[]).estimate(settings).max(fallback)
                        });
                    drawn + footer
                }
                (_, Some(item)) => row_estimate(item, rhythm, footer, content_width),
                (_, None) => self.steps_row_estimate(turn),
            };
            if rows == 0 {
                push_notices(&mut draft, 0);
            }
            rows += 1;
            let fingerprint = self.turn_part_fingerprint(turn, part, key, cached, &common);
            draft.push(DraftRow {
                key,
                revision: fingerprint,
                estimate,
                aliases,
                rhythm: Some(rhythm),
                footer,
                build: RowBuild::TurnPart { turn_index, part },
            });
            push_notices(&mut draft, rows);
        });
        if rows == 0 {
            let mut key = crate::fingerprint::hasher();
            (0u8, &turn.key).hash(&mut key);
            draft.push(DraftRow {
                key: key.finish(),
                revision: common.finish(),
                estimate: 0.0,
                aliases: leading,
                rhythm: None,
                footer: 0.0,
                build: RowBuild::EmptyTurn,
            });
            push_notices(&mut draft, 0);
        }
        let specs = draft
            .into_iter()
            .map(|row| LogicalRowSpec {
                key: row.key,
                revision: row.revision,
                estimate: row.estimate,
                aliases: Rc::from(row.aliases),
                rhythm: row.rhythm,
                footer: row.footer,
                build: row.build,
            })
            .collect();
        TurnMemoEntry {
            key: turn.key.clone(),
            turn_hash: turn.structure_fingerprint(),
            rows: specs,
            items: touched_items,
            has_running_glyph,
            has_coordinating,
            has_delivery_agent,
            has_figures,
            has_page_previews,
            has_edits,
            has_thinking,
            ends_with_answer: self.turn_ends_with_answer(turn, self.at_work()),
            has_notices,
            had_copy_feedback,
            had_preview_request,
            flat_range: 0..0,
            in_rhythm: None,
            in_footer: 0.0,
            out_rhythm: None,
            out_footer: 0.0,
        }
    }

    fn build_prefix_specs(
        &self,
        unloaded: Unloaded,
        theme_key: u64,
        reset_controls: Option<&crate::app::account_ui::resets::Controls>,
    ) -> (PrefixKey, Vec<LogicalRowSpec>) {
        let mut specs = Vec::new();
        let paging_earlier = self.paging() == Some(Page::Earlier);
        let paging_disabled = !self.can_page() || self.paging().is_some();
        let history_notice = self.history_notice_for(Page::Earlier);
        if unloaded.before > 0.0 {
            specs.push(history_space(
                HISTORY_BEFORE_KEY,
                unloaded.before,
                history_notice.clone(),
                theme_key,
                self.target,
            ));
        } else if self.snapshot.has_earlier {
            specs.push(LogicalRowSpec {
                key: EARLIER_HISTORY_KEY,
                revision: hash_value(&(theme_key, self.target, paging_earlier, paging_disabled)),
                estimate: 80.0,
                aliases: Rc::from([]),
                rhythm: Some(Rhythm::Opening),
                footer: 0.0,
                build: RowBuild::EarlierHistory {
                    paging_earlier,
                    disabled: paging_disabled,
                },
            });
        }
        let empty_state = self.nothing_said().then(|| {
            let page = self.empty_page();
            // Where the line above the composer already explains how to
            // continue, omit a second contradictory empty-page caption
            // ("Send a message to begin").
            if self.disconnected
                && !self.comes_back_on_send(self.offers_fresh_conversation())
                && page == super::super::saved_view::EmptyPage::Unbegun
            {
                super::super::saved_view::EmptyPage::Quiet
            } else {
                page
            }
        });
        if let Some(page) = empty_state {
            specs.push(LogicalRowSpec {
                key: EMPTY_STATE_KEY,
                revision: hash_value(&(theme_key, std::mem::discriminant(&page))),
                estimate: 80.0,
                aliases: Rc::from([]),
                rhythm: Some(Rhythm::Opening),
                footer: 0.0,
                build: RowBuild::EmptyState { page },
            });
        }
        let mut unanchored_key = Vec::new();
        for (incident_index, incident) in self.failure_ui.incidents.iter().enumerate() {
            if unanchored_incident(incident) {
                let (spec, card) = self.notice_spec(incident_index, incident, reset_controls);
                unanchored_key.push((incident_index, spec.key, spec.revision, card));
                specs.push(spec);
            }
        }
        let key = PrefixKey {
            unloaded_before_bits: unloaded.before.to_bits(),
            has_earlier: self.snapshot.has_earlier,
            paging_earlier,
            paging_disabled,
            history_notice,
            empty_state,
            unanchored: unanchored_key,
        };
        (key, specs)
    }

    fn build_suffix_specs(
        &self,
        unloaded: Unloaded,
        theme_key: u64,
        transitioning: bool,
    ) -> (SuffixKey, Vec<LogicalRowSpec>) {
        fn hash_local_prompt(prompt: &super::prompt::LocalPrompt, hasher: &mut impl Hasher) {
            prompt.source.id.hash(hasher);
            prompt.presentation.revision.hash(hasher);
            prompt.presentation.prepared.is_some().hash(hasher);
            prompt.attachments.len().hash(hasher);
            for attachment in &prompt.attachments {
                attachment.path.hash(hasher);
                attachment.reference.is_some().hash(hasher);
                if let Some(reference) = &attachment.reference {
                    (
                        reference.id,
                        reference.number,
                        reference.device,
                        &reference.name,
                        &reference.sha256,
                        &reference.extension,
                    )
                        .hash(hasher);
                }
            }
        }
        let mut specs = Vec::new();
        let closing_caption_raw = self.closing();
        // It says how the last turn ended, and what comes of it.
        let waits_after_cut = self.cut_off_waits();
        let cut_off_press = waits_after_cut.then(|| {
            (
                self.limit_wait.is_changing(),
                self.limit_wait.refused().map(str::to_owned),
            )
        });
        let unanswered = self
            .unanswered()
            .filter(|_| !waits_after_cut)
            .map(|unanswered| {
                (
                    unanswered,
                    self.can_repeat_unanswered(),
                    self.signed_in_turn == Some(self.snapshot.turn_generation),
                )
            });
        let unexplained_failure =
            self.unexplained_failure()
                .filter(|_| !waits_after_cut)
                .map(|failed| {
                    (
                        failed,
                        self.composer_is_untouched(),
                        self.finished_stamp.as_ref().map(|stamp| stamp.when.clone()),
                    )
                });
        let cut_off = self.cut_off().map(|cut_off| {
            (
                cut_off,
                self.composer_is_untouched(),
                self.cut_off_request_beside_draft().is_some(),
                self.runs_again(),
            )
        });
        let unknown_outcome = (!waits_after_cut
            && self.finished_outcome() == TurnOutcome::Unknown
            && closing_caption_raw.is_some()
            && self.finished_stamp.is_some())
        .then(|| {
            (
                self.composer_is_untouched(),
                self.snapshot.unknown_turn_stopped_by_reader,
                self.finished_stamp.as_ref().map(|stamp| stamp.when.clone()),
                closing_caption_raw
                    .clone()
                    .map(|(caption, full, _)| (caption, full)),
                self.runs_again(),
            )
        });
        // Every settled turn (whose outcome is known) closes with a unified
        // turn-state row one row below the final message at normal font size,
        // rather than pinning a persistent copy icon inside the answer's footer.
        let closing_caption = if unknown_outcome.is_none() {
            closing_caption_raw.map(|(caption, full, again)| {
                // The row's Copy names the answer and its source exactly.
                let copy_hash = self.closing_answer().and_then(|id| {
                    let item = self
                        .snapshot
                        .items
                        .iter()
                        .rev()
                        .find(|item| item.id == id)?;
                    let source = self.message_copy_source(item);
                    let mut hasher = crate::fingerprint::hasher();
                    (
                        id,
                        self.row_owners.identity(item),
                        source.map(|source| {
                            (source.cache, source.token, source.revision, source.bytes)
                        }),
                    )
                        .hash(&mut hasher);
                    if let Some(feedback) = &self.copy_feedback {
                        (&feedback.key, feedback.refusal.as_deref()).hash(&mut hasher);
                    }
                    Some(hasher.finish())
                });
                (self.closing_outcome(), caption, full, again, copy_hash)
            })
        } else {
            None
        };
        if unknown_outcome.is_some() {
            specs.push(LogicalRowSpec {
                key: 0,
                revision: 0,
                estimate: 80.0,
                aliases: Rc::from([]),
                rhythm: Some(Rhythm::Opening),
                footer: 0.0,
                build: RowBuild::UnknownOutcome,
            });
        } else if unanswered.is_some() {
            specs.push(LogicalRowSpec {
                key: 0,
                revision: 0,
                estimate: 60.0,
                aliases: Rc::from([]),
                rhythm: Some(Rhythm::Opening),
                footer: 0.0,
                build: RowBuild::Unanswered,
            });
        } else if unexplained_failure.is_some() {
            specs.push(LogicalRowSpec {
                key: 0,
                revision: 0,
                estimate: 120.0,
                aliases: Rc::from([]),
                rhythm: Some(Rhythm::Opening),
                footer: 0.0,
                build: RowBuild::UnexplainedFailure,
            });
        } else if cut_off.is_some() {
            specs.push(LogicalRowSpec {
                key: 0,
                revision: 0,
                estimate: 100.0,
                aliases: Rc::from([]),
                rhythm: Some(Rhythm::Opening),
                footer: 0.0,
                build: RowBuild::CutOff,
            });
        } else if let Some((_, caption, full, again, _)) = &closing_caption {
            specs.push(LogicalRowSpec {
                key: CLOSING_CAPTION_KEY,
                revision: hash_value(&(
                    theme_key,
                    self.target,
                    &closing_caption,
                    self.finished_stamp.is_some(),
                )),
                estimate: timeline_row(),
                aliases: Rc::from([]),
                rhythm: Some(Rhythm::Line),
                footer: 0.0,
                build: RowBuild::ClosingCaption {
                    caption: caption.clone(),
                    full: full.clone(),
                    again: again.clone(),
                },
            });
        }
        let history_notice = self.history_notice_for(Page::Newer);
        if unloaded.after > 0.0 {
            specs.push(history_space(
                HISTORY_AFTER_KEY,
                unloaded.after,
                history_notice.clone(),
                theme_key,
                self.target,
            ));
        }
        let queued_hash = self.queued.as_ref().map(|queued| {
            let mut hasher = crate::fingerprint::hasher();
            hash_local_prompt(&queued.prompt, &mut hasher);
            queued
                .admission
                .as_ref()
                .map(|hold| (hold.waiting(), hold.reason()))
                .hash(&mut hasher);
            self.is_draft().hash(&mut hasher);
            self.snapshot.ready.hash(&mut hasher);
            self.commands
                .iter()
                .any(|pending| pending.queued == Some(super::QueuedStep::Prompt))
                .hash(&mut hasher);
            self.thumbnails.version().hash(&mut hasher);
            hasher.finish()
        });
        if queued_hash.is_some() {
            specs.push(LogicalRowSpec {
                key: 0,
                revision: 0,
                estimate: 80.0,
                aliases: Rc::from([]),
                rhythm: Some(Rhythm::Opening),
                footer: 0.0,
                build: RowBuild::Queued,
            });
        }
        let mut local_hasher = crate::fingerprint::hasher();
        let mut local_unconfirmed = 0;
        for unconfirmed in self
            .commands
            .unconfirmed()
            .iter()
            .filter(|unconfirmed| unconfirmed.outgoing.in_transcript())
        {
            hash_local_prompt(&unconfirmed.outgoing.prompt, &mut local_hasher);
            self.standing(unconfirmed).hash(&mut local_hasher);
            specs.push(LogicalRowSpec {
                key: 0,
                revision: 0,
                estimate: 80.0,
                aliases: Rc::from([]),
                rhythm: Some(Rhythm::Opening),
                footer: 0.0,
                build: RowBuild::LocalUnconfirmed(local_unconfirmed),
            });
            local_unconfirmed += 1;
        }
        let mut local_accepted = 0;
        for outgoing in self
            .commands
            .accepted()
            .filter(|outgoing| outgoing.in_transcript())
        {
            hash_local_prompt(&outgoing.prompt, &mut local_hasher);
            specs.push(LogicalRowSpec {
                key: 0,
                revision: 0,
                estimate: 80.0,
                aliases: Rc::from([]),
                rhythm: Some(Rhythm::Opening),
                footer: 0.0,
                build: RowBuild::LocalAccepted(local_accepted),
            });
            local_accepted += 1;
        }
        let mut local_unsent = 0;
        for outgoing in self
            .commands
            .unsent()
            .filter(|outgoing| outgoing.in_transcript())
        {
            hash_local_prompt(&outgoing.prompt, &mut local_hasher);
            specs.push(LogicalRowSpec {
                key: 0,
                revision: 0,
                estimate: 80.0,
                aliases: Rc::from([]),
                rhythm: Some(Rhythm::Opening),
                footer: 0.0,
                build: RowBuild::LocalUnsent(local_unsent),
            });
            local_unsent += 1;
        }
        let mut sent_ahead = 0;
        for (id, prompt) in self.sent_ahead() {
            hash_local_prompt(prompt, &mut local_hasher);
            (self.followup_sending(id), self.disconnected).hash(&mut local_hasher);
            specs.push(LogicalRowSpec {
                key: 0,
                revision: 0,
                estimate: 80.0,
                aliases: Rc::from([]),
                rhythm: Some(Rhythm::Opening),
                footer: 0.0,
                build: RowBuild::SentAhead(sent_ahead),
            });
            sent_ahead += 1;
        }
        if local_unconfirmed + local_accepted + local_unsent + sent_ahead > 0 {
            self.thumbnails.version().hash(&mut local_hasher);
        }
        let local_prompts_hash = local_hasher.finish();
        let tasks = self.task_lines();
        let closing_activity = self
            .closing_activity(transitioning, None)
            .and_then(|(glyph, label)| {
                let helpers = self.helpers_shown();
                let failed = if helpers {
                    Vec::new()
                } else {
                    self.snapshot.subagent_activity().failed
                };
                let has_failure = !failed.is_empty();
                let effective_label = if has_failure {
                    self.conversation_status_with_failures(transitioning, false)
                        .1
                } else {
                    label
                };
                let mut hasher = crate::fingerprint::hasher();
                // The row's accessible name, where it shows other words.
                effective_label.hash(&mut hasher);
                let (shown_glyph, shown_label) =
                    self.closing_line(glyph, effective_label, has_failure, None)?;
                let shown_label = self
                    .closing_tasks(shown_label, tasks.clone(), !has_failure)
                    .words;
                tasks.hash(&mut hasher);
                self.snapshot.left_running.more.hash(&mut hasher);
                helpers.hash(&mut hasher);
                self.agents_beside.get().hash(&mut hasher);
                self.work_shown(None).hash(&mut hasher);
                activity_label(&self.snapshot).hash(&mut hasher);
                self.turn_began.hash(&mut hasher);
                failed.len().hash(&mut hasher);
                for agent in &failed {
                    (&agent.id, &agent.kind, &agent.description, &agent.detail).hash(&mut hasher);
                }
                Some((shown_glyph, shown_label, hasher.finish()))
            })
            // What was stopped is said even when nothing else goes on.
            .or_else(|| {
                (!tasks.is_empty() && !transitioning && self.settled()).then(|| {
                    (
                        TurnStateGlyph::Icon(Icon::Ended),
                        String::new(),
                        hash_value(&tasks),
                    )
                })
            });
        if closing_activity.is_some() {
            specs.push(LogicalRowSpec {
                key: CLOSING_ACTIVITY_KEY,
                revision: hash_value(&(
                    theme_key,
                    self.target,
                    &closing_activity,
                    self.snapshot.busy,
                    self.snapshot.has_later,
                    self.stopping_turn(),
                )),
                estimate: timeline_row(),
                aliases: Rc::from([]),
                rhythm: Some(Rhythm::Line),
                footer: 0.0,
                build: RowBuild::ClosingActivity,
            });
        }
        let key = SuffixKey {
            unknown_outcome,
            unanswered,
            unexplained_failure,
            cut_off,
            cut_off_press,
            closing_caption,
            unloaded_after_bits: unloaded.after.to_bits(),
            history_notice,
            queued_hash,
            local_unconfirmed,
            local_accepted,
            local_unsent,
            sent_ahead,
            local_prompts_hash,
            closing_activity,
        };
        (key, specs)
    }

    /// Builds or reuses the main transcript's shared descriptor table.
    pub(super) fn main_transcript_descriptors(
        &self,
        content_width: f32,
        settings: markdown::Settings,
        dark: bool,
        unloaded: Unloaded,
        transitioning: bool,
        reset_controls: Option<&crate::app::account_ui::resets::Controls>,
    ) -> TranscriptBuild {
        let mut memo_guard = self.transcript_memo.borrow_mut();
        let memo = &mut *memo_guard;

        let failure_expanded_hash = {
            let mut hasher = crate::fingerprint::hasher();
            for incident in &self.failure_ui.incidents {
                self.failure_ui
                    .expanded
                    .contains(&incident.key)
                    .hash(&mut hasher);
            }
            hasher.finish()
        };
        let has_incidents = !self.failure_ui.incidents.is_empty();
        let reset_controls_hash = has_incidents
            .then(|| reset_controls.map(crate::app::account_ui::resets::Controls::fingerprint))
            .flatten();
        let notice_context_hash = if has_incidents {
            hash_value(&(
                self.start_blocked.as_ref().map(std::mem::discriminant),
                std::mem::discriminant(&self.update_wait),
                self.is_draft(),
                self.failed_reply_key(),
                self.limit_words_key(self.failure_ui.incidents.iter()),
            ))
        } else {
            0
        };
        let schedule_stops_hash = if self.schedule_stops.is_empty() {
            0
        } else {
            let mut hasher = crate::fingerprint::hasher();
            self.schedule_stops.len().hash(&mut hasher);
            for stop in &self.schedule_stops {
                std::mem::discriminant(stop).hash(&mut hasher);
                if let ScheduleStop::Job(id) = stop {
                    id.hash(&mut hasher);
                }
            }
            hasher.finish()
        };
        let global = GlobalKey {
            target: self.target,
            dark,
            syntax_theme: self.syntax_theme,
            prose_inks: hash_value(&prose::appearance(&settings)),
            content_width_bits: content_width.to_bits(),
            tool_groups_expanded: self.tool_groups_expanded,
            failure_revision: self.failure_ui.revision,
            failure_expanded_hash,
            working_dir_hash: hash_value(&self.session.launch.recipe.working_directory),
            provider_compacting: self.provider_compacting(),
            edits_messages: self.edits_messages(),
            has_incidents,
            reset_controls_hash,
            notice_context_hash,
            schedule_stops_hash,
        };

        let theme_key = hash_value(&(dark, global.prose_inks));
        let (prefix_key, prefix_specs) =
            self.build_prefix_specs(unloaded, theme_key, reset_controls);
        let (suffix_key, suffix_specs) =
            self.build_suffix_specs(unloaded, theme_key, transitioning);

        let find_state = self.find.as_ref().map(|_| {
            (
                self.find_navigation.search_epoch(),
                find_navigation::render_revision(self.target),
                self.find_matches.stamp(),
            )
        });
        let copy_feedback_hash = self
            .copy_feedback
            .as_ref()
            .map(|feedback| hash_value(&(&feedback.key, feedback.refusal.as_deref())));
        let preview_request_hash = self.preview_request.as_ref().map(|req| {
            let mut hasher = crate::fingerprint::hasher();
            req.hash(&mut hasher);
            self.preview_gallery.hash(&mut hasher);
            hasher.finish()
        });
        let closing_answer = self.closing_answer();
        let closing_answer_hash = closing_answer.map(hash_value);
        let live_tail = (
            self.snapshot.busy && !self.snapshot.has_later,
            self.snapshot
                .finished_at
                .filter(|_| !self.snapshot.has_later),
        );
        let strip_global = (
            self.snapshot.busy && !self.snapshot.has_later,
            self.work_shown(None),
            self.closing_spins(),
            self.wait_on_newest_row(),
            self.steps_asked_about(),
            self.snapshot.items.len(),
        );

        let mut key = TranscriptKey {
            global: global.clone(),
            prefix: prefix_key,
            suffix: suffix_key,
            turns_stamp: self.turns.stamp(),
            cache_stamp: self.cache.stamp(),
            presentation_revision: self.presentation_revision,
            expanded_stamp: self.expanded.stamp(),
            opened_stamp: self.opened.stamp(),
            kept_previews_stamp: self.kept_previews.stamp(),
            edits_unfolded_stamp: self.edits_unfolded.stamp(),
            unfolded_stamp: self.unfolded.stamp(),
            row_expansions_stamp: self.row_expansions.stamp(),
            row_unfolded_stamp: self.row_unfolded.stamp(),
            find_expanded_rows_stamp: self.find_expanded_rows.stamp(),
            find_unfolded_rows_stamp: self.find_unfolded_rows.stamp(),
            find_state,
            copy_feedback_hash,
            preview_request_hash,
            figures_version: self.figures.version(),
            page_previews_version: self.page_previews.version(),
            // Edit cards anywhere read and style their previews in the
            // background, bumping one shared version; a transcript drawing
            // none of them has nothing to rebuild when they land.
            edit_previews_version: if memo.turns.iter().any(|turn| turn.has_edits) {
                edit_card::previews_version()
            } else {
                0
            },
            model_catalogs_version: if memo.turns.iter().any(|turn| turn.has_coordinating) {
                self.model_catalogs.borrow().version()
            } else {
                0
            },
            closing_answer_hash,
            live_tail,
            strip_global,
        };

        // O(1) steady-state fast path: nothing affecting the main transcript changed.
        if memo.key.as_ref() == Some(&key)
            && memo.snapshot_id.matches(&self.snapshot)
            && memo.prose_layout_id.matches(&self.prose_layout)
            && memo.agent_addresses_id.matches(&self.agent_addresses)
            && memo.activity_id.matches(&self.activity)
        {
            #[cfg(test)]
            {
                memo.fast_hits += 1;
            }
            return TranscriptBuild {
                descriptors: Rc::clone(&memo.descriptors),
                builds: Rc::clone(&memo.builds),
                stamp: memo.stamp,
            };
        }

        let dirty = self.dirty_transcript_items.borrow_mut().take();
        let prev_key = memo.key.as_ref();

        let snapshot_changed = prev_key.is_none() || !memo.snapshot_id.matches(&self.snapshot);
        let cache_changed = prev_key.is_none_or(|prev| prev.cache_stamp != key.cache_stamp);
        let prose_layout_changed =
            prev_key.is_none() || !memo.prose_layout_id.matches(&self.prose_layout);
        let agent_addresses_changed =
            prev_key.is_none() || !memo.agent_addresses_id.matches(&self.agent_addresses);
        let activity_changed = prev_key.is_none() || !memo.activity_id.matches(&self.activity);
        let has_continuations = !self.prose_layout.continuations.is_empty();

        // Any disclosure/cache/snapshot mutation not accounted for by a synced
        // targeted hint falls back cleanly to a full turn rebuild.
        let untracked_snapshot = snapshot_changed
            && self.snapshot_synced.borrow().as_ptr() != Arc::as_ptr(&self.snapshot);
        let untracked_cache =
            cache_changed && self.cache_synced_stamp.get() != Some(self.cache.stamp());
        let disclosure_changed = prev_key.is_some_and(|prev| {
            prev.expanded_stamp != key.expanded_stamp
                || prev.opened_stamp != key.opened_stamp
                || prev.kept_previews_stamp != key.kept_previews_stamp
                || prev.edits_unfolded_stamp != key.edits_unfolded_stamp
                || prev.unfolded_stamp != key.unfolded_stamp
                || prev.row_expansions_stamp != key.row_expansions_stamp
                || prev.row_unfolded_stamp != key.row_unfolded_stamp
                || prev.find_expanded_rows_stamp != key.find_expanded_rows_stamp
                || prev.find_unfolded_rows_stamp != key.find_unfolded_rows_stamp
        });
        let untracked_disclosure = disclosure_changed
            && self.disclosure_synced_stamp.get() != Some(self.current_disclosure_stamp());

        let rebuild_all = prev_key.is_none()
            || memo.global.as_ref() != Some(&global)
            || dirty.all
            || untracked_snapshot
            || untracked_cache
            || untracked_disclosure
            || (prose_layout_changed && (has_continuations || memo.prose_layout_had_continuations));

        let turns_stamp_changed = prev_key.is_none_or(|prev| prev.turns_stamp != key.turns_stamp);
        let prefix_changed = prev_key.is_none_or(|prev| prev.prefix != key.prefix);
        let suffix_changed = prev_key.is_none_or(|prev| prev.suffix != key.suffix);

        let new_subagents_fp =
            if rebuild_all || snapshot_changed || agent_addresses_changed || activity_changed {
                if self.snapshot.subagents.is_empty() && self.activity.children.is_empty() {
                    hash_value(&(Arc::as_ptr(&self.agent_addresses) as usize))
                } else {
                    self.subagents_fingerprint()
                }
            } else {
                memo.last_subagents_fp
            };

        if rebuild_all {
            memo.turns.clear();
            memo.turns.reserve(self.turns.len());
            for (turn_index, turn) in self.turns.iter().enumerate() {
                memo.turns.push(self.describe_turn(
                    turn_index,
                    turn,
                    content_width,
                    settings,
                    dark,
                    reset_controls,
                ));
            }
            #[cfg(test)]
            {
                memo.turn_rebuilds += self.turns.len();
            }
            memo.rebuild_indices();
            memo.prefix_rows = prefix_specs;

            let descs = Rc::make_mut(&mut memo.descriptors);
            let builds = Rc::make_mut(&mut memo.builds);
            descs.clear();
            builds.clear();
            let mut last_rhythm = None;
            let mut trailing_footer = 0.0;
            TranscriptMemo::emit_specs(
                &memo.prefix_rows,
                descs,
                builds,
                &mut last_rhythm,
                &mut trailing_footer,
            );
            memo.prefix_len = descs.len();
            memo.prefix_out = (last_rhythm, trailing_footer);
            for turn in &mut memo.turns {
                turn.in_rhythm = last_rhythm;
                turn.in_footer = trailing_footer;
                let start = descs.len();
                TranscriptMemo::emit_specs(
                    &turn.rows,
                    descs,
                    builds,
                    &mut last_rhythm,
                    &mut trailing_footer,
                );
                turn.flat_range = start..descs.len();
                turn.out_rhythm = last_rhythm;
                turn.out_footer = trailing_footer;
            }
            memo.suffix_start = descs.len();
            TranscriptMemo::emit_specs(
                &suffix_specs,
                descs,
                builds,
                &mut last_rhythm,
                &mut trailing_footer,
            );
            memo.stamp = virtualized::DescriptorStamp {
                shape: virtualized::next_revision(),
                revision: virtualized::next_revision(),
                transition: None,
            };
        } else {
            let prev_key = prev_key.expect("checked above");
            let mut dirty_turns: Vec<usize> = Vec::new();
            let mark = |dirty_turns: &mut Vec<usize>, turn_index: usize| {
                if turn_index < self.turns.len() {
                    dirty_turns.push(turn_index);
                }
            };

            for item_index in dirty.items {
                if let Some(turns) = memo.item_to_turns.get(&item_index) {
                    for &turn_index in turns {
                        mark(&mut dirty_turns, turn_index);
                    }
                }
                if let Some(prev_index) = item_index.checked_sub(1)
                    && let Some(prev_turns) = memo.item_to_turns.get(&prev_index)
                {
                    for &turn_index in prev_turns {
                        if memo.turns.get(turn_index).is_some_and(|t| t.has_thinking) {
                            mark(&mut dirty_turns, turn_index);
                        }
                    }
                }
            }
            for turn_key in dirty.turns {
                if let Some(&turn_index) = memo.turn_by_key.get(&turn_key) {
                    mark(&mut dirty_turns, turn_index);
                }
            }

            let turn_count_changed = self.turns.len() != memo.turns.len();
            if turns_stamp_changed || snapshot_changed {
                let working = self.at_work();
                for (turn_index, turn) in self.turns.iter().enumerate() {
                    if memo.turns.get(turn_index).is_none_or(|old| {
                        old.ends_with_answer != self.turn_ends_with_answer(turn, working)
                            || (turns_stamp_changed
                                && old.turn_hash != turn.structure_fingerprint())
                    }) {
                        mark(&mut dirty_turns, turn_index);
                    }
                }
            }

            if prev_key.closing_answer_hash != key.closing_answer_hash {
                for target_id in memo
                    .last_closing_answer
                    .as_deref()
                    .into_iter()
                    .chain(closing_answer)
                {
                    for (index, item) in self.snapshot.items.iter().enumerate() {
                        if item.id == target_id
                            && let Some(turns) = memo.item_to_turns.get(&index)
                        {
                            for &turn_index in turns {
                                mark(&mut dirty_turns, turn_index);
                            }
                        }
                    }
                }
            }
            if prev_key.live_tail != key.live_tail {
                for (turn_index, turn) in memo.turns.iter().enumerate() {
                    if turn.has_thinking {
                        mark(&mut dirty_turns, turn_index);
                    }
                }
            }
            if prev_key.strip_global != key.strip_global {
                for (turn_index, turn) in memo.turns.iter().enumerate() {
                    if turn.has_running_glyph {
                        mark(&mut dirty_turns, turn_index);
                    }
                }
            }
            if new_subagents_fp != memo.last_subagents_fp {
                for (turn_index, turn) in memo.turns.iter().enumerate() {
                    if turn.has_coordinating || turn.has_delivery_agent {
                        mark(&mut dirty_turns, turn_index);
                    }
                }
            }
            if prev_key.find_state != key.find_state {
                for &turn_index in &memo.last_find_matched {
                    mark(&mut dirty_turns, turn_index);
                }
                if self.find.is_some() {
                    for matched_key in self.find_matches.iter() {
                        if let Some(&turn_index) = memo.turn_by_key.get(matched_key) {
                            mark(&mut dirty_turns, turn_index);
                        }
                    }
                }
            }
            if prev_key.copy_feedback_hash != key.copy_feedback_hash {
                for (turn_index, turn) in memo.turns.iter().enumerate() {
                    if turn.had_copy_feedback || (has_incidents && turn.has_notices) {
                        mark(&mut dirty_turns, turn_index);
                    }
                }
                if let Some(feedback) = &self.copy_feedback {
                    let target_id = match &feedback.key {
                        text_copy::CopyKey::Row(row, _) => Some(row.id.as_str()),
                        #[cfg(test)]
                        text_copy::CopyKey::Item(id) | text_copy::CopyKey::Block(id, _) => {
                            Some(id.as_str())
                        }
                        text_copy::CopyKey::Failure(_) | text_copy::CopyKey::SideAnswer(_) => None,
                    };
                    if let Some(id) = target_id {
                        for (index, item) in self.snapshot.items.iter().enumerate() {
                            if item.id == id
                                && let Some(turns) = memo.item_to_turns.get(&index)
                            {
                                for &turn_index in turns {
                                    mark(&mut dirty_turns, turn_index);
                                }
                            }
                        }
                    }
                }
            }
            if prev_key.preview_request_hash != key.preview_request_hash {
                for (turn_index, turn) in memo.turns.iter().enumerate() {
                    if turn.had_preview_request {
                        mark(&mut dirty_turns, turn_index);
                    }
                }
                for row in self.preview_request.iter().chain(&self.preview_gallery) {
                    for (index, item) in self.snapshot.items.iter().enumerate() {
                        if item.id == row.id
                            && let Some(turns) = memo.item_to_turns.get(&index)
                        {
                            for &turn_index in turns {
                                mark(&mut dirty_turns, turn_index);
                            }
                        }
                    }
                }
            }
            if prev_key.figures_version != key.figures_version {
                for (turn_index, turn) in memo.turns.iter().enumerate() {
                    if turn.has_figures {
                        mark(&mut dirty_turns, turn_index);
                    }
                }
            }
            if prev_key.page_previews_version != key.page_previews_version {
                for (turn_index, turn) in memo.turns.iter().enumerate() {
                    if turn.has_page_previews {
                        mark(&mut dirty_turns, turn_index);
                    }
                }
            }
            if prev_key.edit_previews_version != key.edit_previews_version {
                for (turn_index, turn) in memo.turns.iter().enumerate() {
                    if turn.has_edits {
                        mark(&mut dirty_turns, turn_index);
                    }
                }
            }
            if prev_key.model_catalogs_version != key.model_catalogs_version {
                for (turn_index, turn) in memo.turns.iter().enumerate() {
                    if turn.has_coordinating {
                        mark(&mut dirty_turns, turn_index);
                    }
                }
            }

            dirty_turns.sort_unstable();
            dirty_turns.dedup();

            // Nothing changed at all (e.g. metadata-only provider heartbeat).
            if dirty_turns.is_empty() && !turn_count_changed && !prefix_changed && !suffix_changed {
                memo.key = Some(key);
                memo.snapshot_id.record(&self.snapshot);
                memo.prose_layout_id.record(&self.prose_layout);
                memo.prose_layout_had_continuations = has_continuations;
                memo.agent_addresses_id.record(&self.agent_addresses);
                memo.activity_id.record(&self.activity);
                memo.last_subagents_fp = new_subagents_fp;
                return TranscriptBuild {
                    descriptors: Rc::clone(&memo.descriptors),
                    builds: Rc::clone(&memo.builds),
                    stamp: memo.stamp,
                };
            }

            // Recompute only the dirty turns.
            #[cfg(test)]
            {
                memo.turn_rebuilds += dirty_turns.len();
            }
            if self.turns.len() < memo.turns.len() {
                memo.turns.truncate(self.turns.len());
            }
            let mut updated_turns: Vec<(usize, TurnMemoEntry)> =
                Vec::with_capacity(dirty_turns.len());
            for &turn_index in &dirty_turns {
                let entry = self.describe_turn(
                    turn_index,
                    &self.turns[turn_index],
                    content_width,
                    settings,
                    dark,
                    reset_controls,
                );
                updated_turns.push((turn_index, entry));
            }

            // Fast in-place patch when turn count, prefix and suffix are unchanged
            // and every dirty turn keeps its flat row count and outgoing rhythm.
            let mut patched_in_place = false;
            if !turn_count_changed
                && !prefix_changed
                && !suffix_changed
                && !updated_turns.is_empty()
            {
                let mut candidate_slices: Vec<(
                    usize,
                    Vec<virtualized::Descriptor>,
                    Vec<RowBuild>,
                    Option<Rhythm>,
                    f32,
                )> = Vec::with_capacity(updated_turns.len());
                let mut can_patch = true;
                for (turn_index, entry) in &updated_turns {
                    let old = &memo.turns[*turn_index];
                    let mut last_rhythm = old.in_rhythm;
                    let mut trailing_footer = old.in_footer;
                    let mut tmp_descs = Vec::with_capacity(old.flat_range.len());
                    let mut tmp_builds = Vec::with_capacity(old.flat_range.len());
                    TranscriptMemo::emit_specs(
                        &entry.rows,
                        &mut tmp_descs,
                        &mut tmp_builds,
                        &mut last_rhythm,
                        &mut trailing_footer,
                    );
                    if tmp_descs.len() != old.flat_range.len()
                        || last_rhythm != old.out_rhythm
                        || trailing_footer.to_bits() != old.out_footer.to_bits()
                    {
                        can_patch = false;
                        break;
                    }
                    candidate_slices.push((
                        *turn_index,
                        tmp_descs,
                        tmp_builds,
                        last_rhythm,
                        trailing_footer,
                    ));
                }
                if can_patch {
                    let mut shape_same = true;
                    let mut any_changed = false;
                    let mut dirty_min = usize::MAX;
                    let mut dirty_max = 0usize;
                    for ((turn_index, _), (_, tmp_descs, _, _, _)) in
                        updated_turns.iter().zip(&candidate_slices)
                    {
                        let range = &memo.turns[*turn_index].flat_range;
                        for (offset, new_desc) in tmp_descs.iter().enumerate() {
                            let old_desc = &memo.descriptors[range.start + offset];
                            if !old_desc.same_shape(new_desc) {
                                shape_same = false;
                                any_changed = true;
                            } else if old_desc.revision != new_desc.revision
                                || old_desc.estimate.to_bits() != new_desc.estimate.to_bits()
                            {
                                any_changed = true;
                            }
                        }
                        dirty_min = dirty_min.min(range.start);
                        dirty_max = dirty_max.max(range.end);
                    }
                    if any_changed {
                        let descs = Rc::make_mut(&mut memo.descriptors);
                        let builds = Rc::make_mut(&mut memo.builds);
                        for ((turn_index, mut entry), (_, tmp_descs, tmp_builds, out_r, out_f)) in
                            updated_turns.iter().cloned().zip(candidate_slices)
                        {
                            let old = &memo.turns[turn_index];
                            let range = old.flat_range.clone();
                            entry.flat_range = range.clone();
                            entry.in_rhythm = old.in_rhythm;
                            entry.in_footer = old.in_footer;
                            entry.out_rhythm = out_r;
                            entry.out_footer = out_f;
                            for (offset, (new_desc, new_build)) in
                                tmp_descs.into_iter().zip(tmp_builds).enumerate()
                            {
                                let flat_idx = range.start + offset;
                                descs[flat_idx] = new_desc;
                                builds[flat_idx] = new_build;
                            }
                            memo.turns[turn_index] = entry;
                        }
                        if shape_same && memo.stamp.shape != 0 {
                            let prev = memo.stamp.revision;
                            memo.stamp.revision = virtualized::next_revision();
                            memo.stamp.transition = Some((prev, (dirty_min, dirty_max)));
                        } else {
                            memo.stamp = virtualized::DescriptorStamp {
                                shape: virtualized::next_revision(),
                                revision: virtualized::next_revision(),
                                transition: None,
                            };
                        }
                    } else {
                        for ((turn_index, mut entry), (_, _, _, out_r, out_f)) in
                            updated_turns.iter().cloned().zip(candidate_slices)
                        {
                            let old = &memo.turns[turn_index];
                            entry.flat_range = old.flat_range.clone();
                            entry.in_rhythm = old.in_rhythm;
                            entry.in_footer = old.in_footer;
                            entry.out_rhythm = out_r;
                            entry.out_footer = out_f;
                            memo.turns[turn_index] = entry;
                        }
                    }
                    if turns_stamp_changed {
                        memo.rebuild_indices();
                    }
                    patched_in_place = true;
                }
            }

            if !patched_in_place {
                // Install updated turns into `memo.turns` (reusing all untouched turns!).
                let first_dirty_turn = dirty_turns.first().copied();
                for (turn_index, entry) in updated_turns {
                    if turn_index < memo.turns.len() {
                        memo.turns[turn_index] = entry;
                    } else {
                        debug_assert_eq!(turn_index, memo.turns.len());
                        memo.turns.push(entry);
                    }
                }
                if prefix_changed {
                    memo.prefix_rows = prefix_specs;
                }

                // Determine earliest flat offset we can keep verbatim.
                let splice_turn = if prefix_changed {
                    None
                } else if let Some(first) = first_dirty_turn {
                    Some(first)
                } else {
                    Some(memo.turns.len())
                };

                let descs = Rc::make_mut(&mut memo.descriptors);
                let builds = Rc::make_mut(&mut memo.builds);
                let (start_turn, mut last_rhythm, mut trailing_footer) = match splice_turn {
                    None => {
                        descs.clear();
                        builds.clear();
                        let mut r = None;
                        let mut f = 0.0;
                        TranscriptMemo::emit_specs(
                            &memo.prefix_rows,
                            descs,
                            builds,
                            &mut r,
                            &mut f,
                        );
                        memo.prefix_len = descs.len();
                        memo.prefix_out = (r, f);
                        (0, r, f)
                    }
                    Some(0) => {
                        descs.truncate(memo.prefix_len);
                        builds.truncate(memo.prefix_len);
                        (0, memo.prefix_out.0, memo.prefix_out.1)
                    }
                    Some(turn_index) if turn_index <= memo.turns.len() => {
                        let prev_turn = &memo.turns[turn_index - 1];
                        let cut = prev_turn.flat_range.end;
                        descs.truncate(cut);
                        builds.truncate(cut);
                        (turn_index, prev_turn.out_rhythm, prev_turn.out_footer)
                    }
                    Some(_) => {
                        descs.truncate(memo.prefix_len);
                        builds.truncate(memo.prefix_len);
                        (0, memo.prefix_out.0, memo.prefix_out.1)
                    }
                };
                for turn in &mut memo.turns[start_turn..] {
                    turn.in_rhythm = last_rhythm;
                    turn.in_footer = trailing_footer;
                    let start = descs.len();
                    TranscriptMemo::emit_specs(
                        &turn.rows,
                        descs,
                        builds,
                        &mut last_rhythm,
                        &mut trailing_footer,
                    );
                    turn.flat_range = start..descs.len();
                    turn.out_rhythm = last_rhythm;
                    turn.out_footer = trailing_footer;
                }
                memo.suffix_start = descs.len();
                TranscriptMemo::emit_specs(
                    &suffix_specs,
                    descs,
                    builds,
                    &mut last_rhythm,
                    &mut trailing_footer,
                );
                if turns_stamp_changed || turn_count_changed {
                    memo.rebuild_indices();
                }
                memo.stamp = virtualized::DescriptorStamp {
                    shape: virtualized::next_revision(),
                    revision: virtualized::next_revision(),
                    transition: None,
                };
            }
        }

        // Record matched turns for Find delta invalidation.
        memo.last_find_matched.clear();
        if self.find.is_some() {
            for matched_key in self.find_matches.iter() {
                if let Some(&turn_index) = memo.turn_by_key.get(matched_key) {
                    memo.last_find_matched.push(turn_index);
                }
            }
        }
        memo.last_closing_answer = closing_answer.map(str::to_owned);
        memo.last_subagents_fp = new_subagents_fp;
        memo.global = Some(global);
        memo.snapshot_id.record(&self.snapshot);
        memo.prose_layout_id.record(&self.prose_layout);
        memo.prose_layout_had_continuations = has_continuations;
        memo.agent_addresses_id.record(&self.agent_addresses);
        memo.activity_id.record(&self.activity);

        key.model_catalogs_version = if memo.turns.iter().any(|turn| turn.has_coordinating) {
            self.model_catalogs.borrow().version()
        } else {
            0
        };
        memo.key = Some(key);
        self.mark_snapshot_synced();
        self.mark_cache_synced();
        self.mark_disclosure_synced();

        TranscriptBuild {
            descriptors: Rc::clone(&memo.descriptors),
            builds: Rc::clone(&memo.builds),
            stamp: memo.stamp,
        }
    }

    #[cfg(test)]
    pub(super) fn build_transcript_row<'a>(
        &'a self,
        row: &RowBuild,
        revision: u64,
        markdown_settings: markdown::Settings,
        transitioning: bool,
        reset_controls: Option<&crate::app::account_ui::resets::Controls>,
    ) -> Element<'a, Message> {
        match row {
            RowBuild::TurnPart { turn_index, part } => {
                let Some(turn) = self.turns.get(*turn_index) else {
                    return widget::Space::new().into();
                };
                let part = *part;
                retained::kept(revision, move || {
                    self.turn_part_view(turn, part, markdown_settings)
                })
            }
            _ => self.build_owned_transcript_row(
                row,
                markdown_settings,
                transitioning,
                reset_controls,
            ),
        }
    }

    /// Instantiates one mounted main-transcript row as a [`virtualized::BuiltRow`]
    /// so its `'static` element can live inside the column's `Tree` state under
    /// `RetainedSubtree::view_with_layout`.
    pub(super) fn build_transcript_row_built<'a>(
        &'a self,
        row: &RowBuild,
        revision: u64,
        markdown_settings: markdown::Settings,
        transitioning: bool,
        reset_controls: Option<&crate::app::account_ui::resets::Controls>,
    ) -> virtualized::BuiltRow<'a, Message> {
        match row {
            RowBuild::TurnPart { turn_index, part } => {
                let Some(turn) = self.turns.get(*turn_index) else {
                    return virtualized::BuiltRow::Owned(widget::Space::new().into());
                };
                let part = *part;
                virtualized::BuiltRow::Retained {
                    fingerprint: revision,
                    build: Box::new(move || self.turn_part_view(turn, part, markdown_settings)),
                }
            }
            RowBuild::HistorySpace { .. }
            | RowBuild::EarlierHistory { .. }
            | RowBuild::EmptyState { .. }
            | RowBuild::ClosingCaption { .. }
            | RowBuild::ClosingActivity => {
                let row = row.clone();
                virtualized::BuiltRow::Retained {
                    fingerprint: revision,
                    build: Box::new(move || {
                        self.build_owned_transcript_row(
                            &row,
                            markdown_settings,
                            transitioning,
                            None,
                        )
                    }),
                }
            }
            _ => virtualized::BuiltRow::Owned(self.build_owned_transcript_row(
                row,
                markdown_settings,
                transitioning,
                reset_controls,
            )),
        }
    }

    fn build_owned_transcript_row(
        &self,
        row: &RowBuild,
        _markdown_settings: markdown::Settings,
        transitioning: bool,
        reset_controls: Option<&crate::app::account_ui::resets::Controls>,
    ) -> Element<'static, Message> {
        match row {
            RowBuild::Space => widget::Space::new().into(),
            RowBuild::HistorySpace { height, notice } => {
                let observed = self.observed_scroll.clone();
                // Read as it is drawn: scrolling builds no row anew.
                // Nor is anything on its way where nothing kept it.
                let comes = !matches!(notice, Some(HistoryNotice::NotKept { .. }));
                let outlined = move || {
                    let observed = observed.borrow();
                    comes && !observed.get(&None).is_some_and(|scroll| scroll.at_newest())
                };
                let notice = notice.clone().map(|notice| self.history_notice(notice));
                super::unloaded::space(*height, outlined, notice)
            }
            RowBuild::EarlierHistory {
                paging_earlier,
                disabled,
            } => earlier_history_view(self.target, *paging_earlier, *disabled),
            RowBuild::EmptyState {
                page: super::saved_view::EmptyPage::Unread { retries: true },
            } => widget::container(self.history_notice(HistoryNotice::Failed {
                page: Page::Earlier,
                cause: Cause::Refused,
                retries: true,
            }))
            .padding(space::XXL)
            .into(),
            RowBuild::EmptyState { page } => widget::container(
                design::transcript(page.says())
                    .class(cosmic::theme::Text::Custom(design::muted_text)),
            )
            .center_x(Length::Fill)
            .padding(space::XXL)
            .into(),
            RowBuild::Notice {
                incident_index,
                anchor,
            } => {
                if let Some(incident) = self.failure_ui.incidents.get(*incident_index) {
                    let (notice, _) = self.failure_notice(incident, reset_controls);
                    widget::container(notice).id(anchor.clone()).into()
                } else {
                    widget::Space::new().into()
                }
            }
            RowBuild::TurnPart { .. } => unreachable!("TurnPart uses BuiltRow::Retained"),
            RowBuild::EmptyTurn => widget::Space::new().into(),
            RowBuild::UnknownOutcome => self
                .unknown_outcome_notice()
                .unwrap_or_else(|| widget::Space::new().into()),
            RowBuild::Unanswered => self
                .unanswered_notice()
                .unwrap_or_else(|| widget::Space::new().into()),
            RowBuild::UnexplainedFailure => self
                .unexplained_failure_card()
                .unwrap_or_else(|| widget::Space::new().into()),
            RowBuild::CutOff => self
                .cut_off_card()
                .unwrap_or_else(|| widget::Space::new().into()),
            RowBuild::ClosingCaption {
                caption,
                full,
                again,
            } => self.settled_turn_row(caption.clone(), full.clone(), again.clone()),
            RowBuild::Queued => self
                .queued
                .as_ref()
                .map(|queued| self.queued_view(queued))
                .unwrap_or_else(|| widget::Space::new().into()),
            RowBuild::LocalUnconfirmed(nth) => self
                .commands
                .unconfirmed()
                .iter()
                .filter(|unconfirmed| unconfirmed.outgoing.in_transcript())
                .nth(*nth)
                .map(|unconfirmed| {
                    self.local_prompt_view(
                        &unconfirmed.outgoing.prompt,
                        LocalStatus::Unconfirmed(
                            unconfirmed.outgoing.delivery,
                            self.standing(unconfirmed),
                        ),
                        None,
                    )
                })
                .unwrap_or_else(|| widget::Space::new().into()),
            RowBuild::LocalAccepted(nth) => self
                .commands
                .accepted()
                .filter(|outgoing| outgoing.in_transcript())
                .nth(*nth)
                .map(|outgoing| self.local_prompt_view(&outgoing.prompt, LocalStatus::Sent, None))
                .unwrap_or_else(|| widget::Space::new().into()),
            RowBuild::LocalUnsent(nth) => self
                .commands
                .unsent()
                .filter(|outgoing| outgoing.in_transcript())
                .nth(*nth)
                .map(|outgoing| {
                    self.local_prompt_view(
                        &outgoing.prompt,
                        LocalStatus::Waiting("Sending…".into()),
                        None,
                    )
                })
                .unwrap_or_else(|| widget::Space::new().into()),
            RowBuild::SentAhead(nth) => self
                .sent_ahead()
                .nth(*nth)
                .map(|(id, prompt)| self.sent_ahead_view(id, prompt))
                .unwrap_or_else(|| widget::Space::new().into()),
            RowBuild::ClosingActivity => {
                let tasks = self.task_lines();
                if let Some((glyph, label)) = self.closing_activity(transitioning, None) {
                    let failure = (!self.helpers_shown())
                        .then(|| self.agent_failure_control())
                        .flatten();
                    let label = if failure.is_some() {
                        self.conversation_status_with_failures(transitioning, false)
                            .1
                    } else {
                        label
                    };
                    if tasks.is_empty() {
                        self.closing_row(glyph, label, failure, None)
                    } else {
                        self.closing_line(glyph, label, failure.is_some(), None)
                            .map(|(glyph, words)| {
                                let closing = self.closing_tasks(words, tasks, failure.is_none());
                                self.closing_tasks_row(glyph, closing, failure)
                            })
                    }
                    .unwrap_or_else(|| widget::Space::new().into())
                } else if tasks.is_empty() {
                    widget::Space::new().into()
                } else {
                    let ended = TurnStateGlyph::Icon(Icon::Ended);
                    let closing = self.closing_tasks(String::new(), tasks, true);
                    self.closing_tasks_row(ended, closing, None)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::chat_ui::tests::publish_runtime;
    use iced::advanced::layout;
    use iced::advanced::widget::Tree;

    fn text_item(id: &str, role: chat::Role, body: &str, at: u64) -> chat::Item {
        chat::Item {
            id: id.into(),
            role,
            content: ItemContent::Text {
                text: body.into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            at: Some(at),
            started_at: None,
        }
    }

    fn tool_item(id: &str, command: &str, at: u64) -> chat::Item {
        chat::Item {
            id: id.into(),
            role: chat::Role::Assistant,
            content: ItemContent::Command {
                command: command.into(),
                label: String::new(),
                working_directory: String::new(),
                action: Default::default(),
                output: "ok\n".into(),
                status: chat::ToolStatus::Succeeded,
                exit_code: Some(0),
                duration_ms: Some(120),
            },
            at: Some(at),
            started_at: Some(at.saturating_sub(120)),
        }
    }

    fn seeded_turns(count: usize) -> Vec<chat::Item> {
        let mut items = Vec::with_capacity(count * 3);
        for turn in 0..count {
            let base = (turn as u64 + 1) * 10_000;
            items.push(text_item(
                &format!("p-{turn}"),
                chat::Role::User,
                &format!("Prompt for turn {turn}"),
                base,
            ));
            items.push(tool_item(
                &format!("t-{turn}"),
                &format!("echo step-{turn}"),
                base + 1_000,
            ));
            items.push(text_item(
                &format!("a-{turn}"),
                chat::Role::Assistant,
                &format!("Answer for turn {turn} with prose content."),
                base + 2_000,
            ));
        }
        items
    }

    #[test]
    fn idle_frames_hit_fast_path_and_skip_anchored_bounds_scan() {
        let items = seeded_turns(25);
        let (runtime, _handle) = frame_cost::live_runtime(&items);
        let shortcuts = crate::settings::KeyboardShortcuts::default();
        let renderer = crate::app::tests::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, 600.0));

        // Frame 1: cold build populates all 25 turns and settles anchoring.
        let mut elem1 = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
        let mut tree = Tree::new(&elem1);
        let _ = elem1.as_widget_mut().layout(&mut tree, &renderer, &limits);
        assert_eq!(runtime.transcript_memo.borrow().turn_rebuilds, 25);
        assert_eq!(runtime.transcript_memo.borrow().fast_hits, 0);

        // Frame 2 & 3: completely unchanged idle frames hit the O(1) memo fast
        // path and skip Anchored::layout's full placeholder bounds scan.
        let scans_before = scroll::anchored_bounds_scans();
        for expected_hits in 1..=2 {
            let mut elem = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
            tree.diff(elem.as_widget_mut());
            let _ = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
            let memo = runtime.transcript_memo.borrow();
            assert_eq!(
                memo.turn_rebuilds, 25,
                "idle frame must not rebuild any turns"
            );
            assert_eq!(memo.fast_hits, expected_hits);
        }
        assert_eq!(
            scroll::anchored_bounds_scans(),
            scans_before,
            "steady idle frames must skip Anchored::layout's full ItemBounds scan"
        );
    }

    /// Draws `runtime`, and says how many turns were built and how many draws
    /// took what was there, both so far.
    fn draw(runtime: &Runtime) -> (usize, usize) {
        let shortcuts = crate::settings::KeyboardShortcuts::default();
        let renderer = crate::app::tests::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, 600.0));
        let mut element = super::super::tests::view_with(runtime, &shortcuts, 720.0);
        let mut tree = Tree::new(&element);
        let _ = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let memo = runtime.transcript_memo.borrow();
        (memo.turn_rebuilds, memo.fast_hits)
    }

    #[test]
    fn a_pass_that_changes_nothing_keeps_the_fast_path() {
        let (mut runtime, _handle) = frame_cost::live_runtime(&seeded_turns(8));
        let (rebuilds, hits) = draw(&runtime);
        let snapshot = runtime.snapshot.clone();
        drop(runtime.prepare_transcript_cache(&snapshot));
        assert_eq!(draw(&runtime), (rebuilds, hits + 1));
    }

    #[test]
    fn messages_that_finished_parsing_are_installed_in_one_update() {
        let (mut runtime, handle) = frame_cost::live_runtime(&seeded_turns(8));
        publish_runtime(&mut runtime, &handle, |snapshot| {
            for id in ["a-1", "a-4", "a-6"] {
                let answer = snapshot.items.iter_mut().find(|item| item.id == id);
                let answer = Arc::make_mut(answer.expect("the answer"));
                if let ItemContent::Text { text, .. } = &mut answer.content {
                    *text = format!("Another answer in {id}.");
                }
            }
        });
        let (rebuilds, hits) = draw(&runtime);
        let revision = runtime.presentation_revision;

        assert_eq!(preparation::parse_staged_for_test(&runtime), 3);
        runtime.install_prepared();
        assert_eq!(runtime.presentation_revision, revision + 1);
        assert!(!runtime.cache.values().any(|cached| cached.preparing));
        assert_eq!(
            draw(&runtime),
            (rebuilds + 3, hits),
            "only the turns they are in are built again"
        );
    }

    #[test]
    fn hearing_whether_messages_can_be_edited_draws_them_again() {
        let (runtime, handle) = frame_cost::live_runtime(&seeded_turns(8));
        assert!(!runtime.edits_messages());
        let (rebuilds, hits) = draw(&runtime);
        handle.fixture_branches_before();
        assert!(runtime.edits_messages());
        assert_eq!(draw(&runtime), (rebuilds + 8, hits));
        assert_eq!(draw(&runtime), (rebuilds + 8, hits + 1));
    }

    #[test]
    fn streaming_into_last_turn_reuses_all_earlier_turns_and_preserves_shape_stamp() {
        let items = seeded_turns(20);
        let (mut runtime, handle) = frame_cost::live_runtime(&items);
        publish_runtime(&mut runtime, &handle, |snapshot| {
            snapshot.busy = true;
        });
        let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);

        let initial = runtime.main_transcript_descriptors(
            720.0,
            settings,
            false,
            Unloaded::default(),
            false,
            None,
        );
        assert_eq!(runtime.transcript_memo.borrow().turn_rebuilds, 20);
        let initial_shape = initial.stamp.shape;
        let initial_first_rev = initial.descriptors[0].revision;
        let last_turn_range = runtime.transcript_memo.borrow().turns[19]
            .flat_range
            .clone();
        let mut prev_stamp = initial.stamp;
        let mut prev_last_rev = initial.descriptors[last_turn_range.end - 1].revision;
        let mut expected_rebuilds = 20;

        // Stream 5 chunks into the last item of turn 19 (preserving earlier Arc<Item>s,
        // as the daemon/client snapshot delta path does).
        for chunk in 1..=5 {
            publish_runtime(&mut runtime, &handle, |snapshot| {
                snapshot.busy = true;
                if let ItemContent::Text { text, .. } =
                    &mut Arc::make_mut(snapshot.items.last_mut().unwrap()).content
                {
                    text.push_str(&format!(" streamed-chunk-{chunk}"));
                }
            });
            let built = runtime.main_transcript_descriptors(
                720.0,
                settings,
                false,
                Unloaded::default(),
                false,
                None,
            );
            expected_rebuilds += 1;
            let memo = runtime.transcript_memo.borrow();
            assert_eq!(
                memo.turn_rebuilds, expected_rebuilds,
                "streaming chunk {chunk} must rebuild only the tail turn"
            );
            assert_eq!(
                built.stamp.shape, initial_shape,
                "streaming text into an existing row must preserve shape stamp"
            );
            assert_ne!(built.stamp.revision, prev_stamp.revision);
            assert_eq!(
                built.stamp.transition.map(|(from, _)| from),
                Some(prev_stamp.revision),
                "streaming update must emit an incremental transition from the prior revision"
            );
            let (_, (start, end)) = built.stamp.transition.unwrap();
            assert!(
                end - start <= 10,
                "dirty slice must cover only the tail turn, got {start}..{end}"
            );
            assert_eq!(
                built.descriptors[0].revision, initial_first_rev,
                "earlier turns must keep identical descriptors"
            );
            let new_last_rev = built.descriptors[last_turn_range.end - 1].revision;
            assert_ne!(new_last_rev, prev_last_rev);
            prev_stamp = built.stamp;
            prev_last_rev = new_last_rev;
        }
    }

    #[test]
    fn invalidates_correctly_on_fold_copy_find_theme_width_and_history_prepend() {
        let mut items = seeded_turns(12);
        let (mut runtime, handle) = frame_cost::live_runtime(&items);
        let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
        let render = |runtime: &Runtime, width: f32, dark: bool| {
            runtime.main_transcript_descriptors(
                width,
                settings,
                dark,
                Unloaded::default(),
                false,
                None,
            )
        };

        let base = render(&runtime, 720.0, false);
        assert_eq!(runtime.transcript_memo.borrow().turn_rebuilds, 12);
        let turn_3_range = runtime.transcript_memo.borrow().turns[3].flat_range.clone();
        let turn_3_before: Vec<u64> = base.descriptors[turn_3_range.clone()]
            .iter()
            .map(|d| d.revision)
            .collect();

        // 1. Toggle step strip open on turn 3 -> rebuilds ONLY turn 3.
        let key_3 = runtime.turns[3].key.clone();
        runtime.ensure_disclosure_synced();
        runtime.opened.edit().insert(key_3.clone(), true);
        runtime.note_disclosure_turn(key_3);
        let after_open = render(&runtime, 720.0, false);
        assert_eq!(runtime.transcript_memo.borrow().turn_rebuilds, 13);
        let turn_3_after_open: Vec<u64> = after_open.descriptors[turn_3_range.clone()]
            .iter()
            .map(|d| d.revision)
            .collect();
        assert_ne!(turn_3_after_open, turn_3_before);

        // 2. Toggle individual tool expanded on turn 5 -> rebuilds ONLY turn 5.
        let tool_5 = runtime.snapshot.items[5 * 3 + 1].clone();
        runtime.ensure_disclosure_synced();
        runtime.expanded.edit().insert(tool_5.id.clone());
        runtime.note_disclosure_item(&tool_5);
        let turn_5_range = runtime.transcript_memo.borrow().turns[5].flat_range.clone();
        let turn_5_before: Vec<u64> = after_open.descriptors[turn_5_range.clone()]
            .iter()
            .map(|d| d.revision)
            .collect();
        let after_expand = render(&runtime, 720.0, false);
        assert_eq!(runtime.transcript_memo.borrow().turn_rebuilds, 14);
        let turn_5_after: Vec<u64> = after_expand.descriptors[turn_5_range.clone()]
            .iter()
            .map(|d| d.revision)
            .collect();
        assert_ne!(turn_5_after, turn_5_before);

        // 3. Copy feedback on turn 2 answer -> rebuilds ONLY turn 2; clearing restores.
        let turn_2_range = runtime.transcript_memo.borrow().turns[2].flat_range.clone();
        let turn_2_before: Vec<u64> = after_expand.descriptors[turn_2_range.clone()]
            .iter()
            .map(|d| d.revision)
            .collect();
        drop(runtime.tell_copy(text_copy::CopyKey::of("a-2".into(), None), None));
        let after_copy = render(&runtime, 720.0, false);
        assert_eq!(runtime.transcript_memo.borrow().turn_rebuilds, 15);
        let turn_2_copied: Vec<u64> = after_copy.descriptors[turn_2_range.clone()]
            .iter()
            .map(|d| d.revision)
            .collect();
        assert_ne!(turn_2_copied, turn_2_before);
        runtime.copy_feedback = None;
        let after_clear_copy = render(&runtime, 720.0, false);
        assert_eq!(runtime.transcript_memo.borrow().turn_rebuilds, 16);
        let turn_2_restored: Vec<u64> = after_clear_copy.descriptors[turn_2_range.clone()]
            .iter()
            .map(|d| d.revision)
            .collect();
        assert_eq!(turn_2_restored, turn_2_before);

        // 4. Find highlight on turn 4 -> rebuilds ONLY turn 4.
        let turn_4_range = runtime.transcript_memo.borrow().turns[4].flat_range.clone();
        let turn_4_before: Vec<u64> = after_clear_copy.descriptors[turn_4_range.clone()]
            .iter()
            .map(|d| d.revision)
            .collect();
        runtime.find = Some("turn 4".into());
        runtime
            .find_matches
            .edit()
            .insert(runtime.turns[4].key.clone());
        let after_find = render(&runtime, 720.0, false);
        assert_eq!(runtime.transcript_memo.borrow().turn_rebuilds, 17);
        let turn_4_found: Vec<u64> = after_find.descriptors[turn_4_range.clone()]
            .iter()
            .map(|d| d.revision)
            .collect();
        assert_ne!(turn_4_found, turn_4_before);
        runtime.find = None;
        runtime.find_matches.edit().clear();
        let _ = render(&runtime, 720.0, false);
        assert_eq!(runtime.transcript_memo.borrow().turn_rebuilds, 18);

        // 5. Theme change (dark: false -> true) invalidates all turns.
        let before_theme = render(&runtime, 720.0, false);
        let after_dark = render(&runtime, 720.0, true);
        assert_eq!(runtime.transcript_memo.borrow().turn_rebuilds, 30);
        assert_ne!(
            after_dark.descriptors[0].revision,
            before_theme.descriptors[0].revision
        );

        // 6. Width change invalidates all turns and updates estimates.
        let _ = render(&runtime, 320.0, true);
        assert_eq!(runtime.transcript_memo.borrow().turn_rebuilds, 42);

        // 7. History prepend inserts older turn at index 0 and updates aliases/count.
        let before_len = runtime.transcript_memo.borrow().descriptors.len();
        items.insert(
            0,
            text_item("older-answer", chat::Role::Assistant, "Earlier reply", 500),
        );
        items.insert(
            0,
            text_item("older-prompt", chat::Role::User, "Earlier prompt", 100),
        );
        publish_runtime(&mut runtime, &handle, |snapshot| {
            snapshot.items = items.iter().cloned().map(Arc::new).collect();
        });
        let after_prepend = render(&runtime, 320.0, true);
        assert!(after_prepend.descriptors.len() > before_len);
        assert!(
            after_prepend.descriptors[0]
                .aliases
                .contains(&scroll::item_id("older-prompt")),
            "prepended history must appear at the start of the cached descriptor table"
        );
    }

    /// What a sentence the agent writes is depends on what it does next, so
    /// the command it goes on to moves nothing: the row beneath the sentence
    /// stays where it is until the closing caption takes its place.
    #[test]
    fn a_sentence_keeps_what_is_beneath_it_in_place_until_the_agent_is_done() {
        fn beneath(runtime: &Runtime) -> (f32, bool) {
            let settings =
                design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
            let built = runtime.main_transcript_descriptors(
                720.0,
                settings,
                false,
                Unloaded::default(),
                false,
                None,
            );
            let sentence = scroll::item_id("a-3");
            let at = (built.descriptors.iter())
                .position(|row| row.aliases.contains(&sentence))
                .expect("the sentence is drawn");
            let gap = &built.descriptors[at + 1];
            assert!(gap.space && built.descriptors.len() > at + 2);
            let closes = matches!(built.builds[at + 2], RowBuild::ClosingCaption { .. });
            (gap.estimate, closes)
        }
        let (mut runtime, handle) = frame_cost::live_runtime(&seeded_turns(4));
        publish_runtime(&mut runtime, &handle, |snapshot| snapshot.busy = true);
        assert_eq!(beneath(&runtime), (step::GAP_M, false), "written");

        publish_runtime(&mut runtime, &handle, |snapshot| {
            snapshot
                .items
                .push(Arc::new(tool_item("t-next", "cargo check", 43_000)));
        });
        assert_eq!(beneath(&runtime), (step::GAP_M, false), "a command");

        // The turn is over, but not the work: no caption closes it yet.
        publish_runtime(&mut runtime, &handle, |snapshot| {
            snapshot.items.pop();
            snapshot.busy = false;
            snapshot
                .subagents
                .push(crate::app::chat_ui::tests::subagent(
                    "child",
                    chat::ToolStatus::Running,
                    Vec::new(),
                ));
        });
        assert_eq!(beneath(&runtime), (step::GAP_M, false), "a subagent works");

        publish_runtime(&mut runtime, &handle, |snapshot| {
            snapshot.subagents[0].status = chat::ToolStatus::Succeeded;
            snapshot.finished_at = Some(50_000);
        });
        assert_eq!(beneath(&runtime), (step::GAP_L, true), "done");
    }

    #[test]
    fn untracked_cache_edit_before_tracked_prepare_still_rebuilds_affected_turn() {
        let items = seeded_turns(6);
        let (mut runtime, handle) = frame_cost::live_runtime(&items);
        let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
        let render = |rt: &Runtime| {
            rt.main_transcript_descriptors(720.0, settings, false, Unloaded::default(), false, None)
        };

        let before = render(&runtime);
        let turn_1_range = runtime.transcript_memo.borrow().turns[1].flat_range.clone();
        let turn_1_before: Vec<u64> = before.descriptors[turn_1_range.clone()]
            .iter()
            .map(|d| d.revision)
            .collect();

        // Simulate an untracked cache mutation (e.g. images::complete,
        // rehighlight, set_pull_request_labels) on turn 1's answer.
        if let Some(cached) = runtime.cache.edit().get_mut("a-1") {
            cached.revision = CachedItem::next_revision();
        }
        // Before view() runs, a tracked snapshot/cache update touches only the
        // tail turn. The prior untracked edit must NOT be swallowed.
        publish_runtime(&mut runtime, &handle, |snapshot| {
            let last = Arc::make_mut(snapshot.items.last_mut().expect("last item"));
            if let ItemContent::Text { text, .. } = &mut last.content {
                text.push_str(" tail delta");
            }
        });

        let after = render(&runtime);
        let turn_1_after: Vec<u64> = after.descriptors[turn_1_range]
            .iter()
            .map(|d| d.revision)
            .collect();
        assert_ne!(
            turn_1_after, turn_1_before,
            "untracked cache edit before a tracked update must not be swallowed"
        );
    }

    #[test]
    fn colliding_row_id_toggle_at_earlier_turn_rebuilds_earlier_turn() {
        let items = vec![
            text_item("p-0", chat::Role::User, "First prompt", 10_000),
            tool_item("shared-tool", "echo first", 11_000),
            text_item("a-0", chat::Role::Assistant, "First answer", 12_000),
            text_item("p-1", chat::Role::User, "Second prompt", 20_000),
            tool_item("shared-tool", "echo second", 21_000),
            text_item("a-1", chat::Role::Assistant, "Second answer", 22_000),
        ];
        let (mut runtime, _handle) = frame_cost::live_runtime(&items);
        let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
        let render = |rt: &Runtime| {
            rt.main_transcript_descriptors(720.0, settings, false, Unloaded::default(), false, None)
        };

        // Open both strips so the colliding tool rows appear directly in turns 0 and 1.
        let key_0 = runtime.turns[0].key.clone();
        let key_1 = runtime.turns[1].key.clone();
        runtime.opened.edit().insert(key_0, true);
        runtime.opened.edit().insert(key_1, true);
        let before = render(&runtime);
        let turn_0_range = runtime.transcript_memo.borrow().turns[0].flat_range.clone();
        let turn_0_before: Vec<u64> = before.descriptors[turn_0_range.clone()]
            .iter()
            .map(|d| d.revision)
            .collect();
        let rebuilds_before = runtime.transcript_memo.borrow().turn_rebuilds;

        // Toggle the EARLIER colliding item (index 1, in turn 0), not index 4 (turn 1).
        let earlier = runtime.snapshot.items[1].clone();
        assert_eq!(earlier.id, "shared-tool");
        let row = runtime.row_target(&earlier);
        runtime.ensure_disclosure_synced();
        runtime.row_expansions.edit().push((row, true));
        runtime.note_disclosure_item(&earlier);

        let after = render(&runtime);
        let turn_0_after: Vec<u64> = after.descriptors[turn_0_range]
            .iter()
            .map(|d| d.revision)
            .collect();
        assert_eq!(
            runtime.transcript_memo.borrow().turn_rebuilds,
            rebuilds_before + 1,
            "toggling the earlier colliding item should rebuild only turn 0"
        );
        assert_ne!(
            turn_0_after, turn_0_before,
            "earlier colliding item's turn must reflect the toggle"
        );
    }

    #[test]
    fn waiting_subagent_elapsed_timer_ticks_while_parent_is_idle() {
        use iced::advanced::{Layout, Shell, clipboard, layout, mouse, widget::Tree};
        use iced::{Event, Point, Rectangle, Size, window};
        use std::time::{Duration, Instant};

        let items = vec![
            text_item("p-0", chat::Role::User, "Run subagent", 10_000),
            chat::Item {
                id: "delivery-0".into(),
                role: chat::Role::User,
                content: ItemContent::Delivery {
                    kind: chat::DeliveryKind::Report,
                    from: String::new(),
                    sender: "worker-1".into(),
                    summary: "Agent \"Inspect\" finished".into(),
                    body: "Waiting on approval.".into(),
                },
                at: Some(11_000),
                started_at: Some(11_000),
            },
        ];
        let (mut runtime, handle) = frame_cost::live_runtime(&items);
        let t0 = Instant::now();
        publish_runtime(&mut runtime, &handle, |snapshot| {
            snapshot.busy = false;
            snapshot.subagents.push(chat::Subagent {
                id: "worker-1".into(),
                kind: "Scout".into(),
                description: "Waiting on approval".into(),
                status: chat::ToolStatus::Waiting,
                model: None,
                waiting: true,
                detail: String::new(),
                background: true,
                items: vec![Arc::new(text_item(
                    "child-0",
                    chat::Role::Assistant,
                    "Working...",
                    11_000,
                ))],
            });
        });
        runtime.set_source_clock(Some(chat::client::SourceClock::for_test(11_500, t0)));

        let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
        let render = |rt: &Runtime| {
            rt.main_transcript_descriptors(720.0, settings, false, Unloaded::default(), false, None)
        };

        let initial = render(&runtime);
        let rebuilds_initial = runtime.transcript_memo.borrow().turn_rebuilds;
        let fast_hits_initial = runtime.transcript_memo.borrow().fast_hits;

        // Advancing the shared clock does NOT invalidate TranscriptMemo: the
        // steady-state fast path hits with zero turn rebuilds!
        runtime.set_source_clock(Some(chat::client::SourceClock::for_test(16_000, t0)));
        let next = render(&runtime);
        assert_eq!(
            runtime.transcript_memo.borrow().turn_rebuilds,
            rebuilds_initial,
            "live elapsed seconds must not rebuild turns in TranscriptMemo"
        );
        assert_eq!(
            runtime.transcript_memo.borrow().fast_hits,
            fast_hits_initial + 1,
            "steady-state memo fast path must hit while a waiting subagent ticks"
        );

        // Build the delivery row and verify its live ElapsedLabel ticks on
        // RedrawRequested while the parent is idle and memo stays untouched.
        let delivery_idx = next
            .builds
            .iter()
            .position(|build| {
                matches!(
                    build,
                    RowBuild::TurnPart {
                        part: TurnPart::Prompt(1),
                        ..
                    }
                )
            })
            .expect("delivery row");
        let mut row = runtime.build_transcript_row(
            &next.builds[delivery_idx],
            next.descriptors[delivery_idx].revision,
            settings,
            false,
            None,
        );
        let renderer = crate::app::tests::headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(720.0, 200.0));
        let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, 200.0));
        let mut tree = Tree::new(row.as_widget());
        let mut node = row.as_widget_mut().layout(&mut tree, &renderer, &limits);

        let texts = |row: &mut Element<'_, Message>, tree: &mut Tree, node: &layout::Node| {
            let mut collector = test_support::Texts::default();
            row.as_widget_mut()
                .operate(tree, Layout::new(node), &renderer, &mut collector);
            collector.0
        };
        let t_tick = t0 + Duration::from_secs(2);
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        row.as_widget_mut().update(
            &mut tree,
            &Event::Window(window::Event::RedrawRequested(t_tick)),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &viewport,
        );
        assert!(
            matches!(shell.redraw_request(), window::RedrawRequest::At(_)),
            "mounted waiting subagent row must schedule its next second redraw"
        );
        if shell.is_layout_invalid() {
            node = row.as_widget_mut().layout(&mut tree, &renderer, &limits);
        }
        let shown = texts(&mut row, &mut tree, &node);
        assert!(
            shown.iter().any(|text| text == "7s"),
            "expected live elapsed 7s (16_000 + 2_000 - 11_000), got {shown:?}"
        );
        drop(row);

        // Once the subagent settles, TranscriptMemo invalidates that turn so it
        // switches to its fixed settled duration.
        publish_runtime(&mut runtime, &handle, |snapshot| {
            snapshot.subagents[0].status = chat::ToolStatus::Succeeded;
            snapshot.subagents[0].waiting = false;
            Arc::make_mut(&mut snapshot.subagents[0].items[0]).at = Some(25_000);
        });
        let settled = render(&runtime);
        assert_eq!(
            runtime.transcript_memo.borrow().turn_rebuilds,
            rebuilds_initial + 1,
            "settling the waiting subagent must rebuild its turn"
        );
        assert_ne!(
            settled.descriptors[delivery_idx].revision, initial.descriptors[delivery_idx].revision,
            "settled delivery row revision must change"
        );
    }

    #[test]
    fn local_unconfirmed_uses_filtered_ordinal_after_non_transcript_removal() {
        let items = seeded_turns(2);
        let (mut runtime, _handle) = frame_cost::live_runtime(&items);
        let queued_outgoing = commands::Outgoing::new(
            "queued non-transcript".into(),
            Vec::new(),
            PromptMode::Queue,
            &runtime.snapshot,
        );
        let queued_key = queued_outgoing.delivery;
        let send_outgoing = commands::Outgoing::new(
            "visible unconfirmed prompt".into(),
            Vec::new(),
            PromptMode::Send,
            &runtime.snapshot,
        );
        runtime
            .commands
            .return_unconfirmed(queued_outgoing, chat::Command::Interrupt);
        runtime
            .commands
            .return_unconfirmed(send_outgoing, chat::Command::Interrupt);

        let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
        let build1 = runtime.main_transcript_descriptors(
            720.0,
            settings,
            false,
            Unloaded::default(),
            false,
            None,
        );
        assert!(
            build1
                .builds
                .iter()
                .any(|row| matches!(row, RowBuild::LocalUnconfirmed(0))),
            "in-transcript unconfirmed row must use filtered ordinal 0, not unfiltered vec index 1"
        );

        // Removing the preceding non-transcript unconfirmed entry keeps the
        // filtered count at 1; the cached RowBuild::LocalUnconfirmed(0) must
        // still resolve the surviving in-transcript message rather than blank Space.
        assert!(runtime.commands.take_unconfirmed(queued_key).is_some());
        let build2 = runtime.main_transcript_descriptors(
            720.0,
            settings,
            false,
            Unloaded::default(),
            false,
            None,
        );
        let row = build2
            .builds
            .iter()
            .find(|row| matches!(row, RowBuild::LocalUnconfirmed(_)))
            .expect("surviving unconfirmed row");
        assert!(matches!(row, RowBuild::LocalUnconfirmed(0)));
        let mut rendered = runtime.build_transcript_row(row, 0, settings, false, None);
        let labels =
            crate::app::chat_ui::test_support::texts(&mut rendered, iced::Size::new(720.0, 200.0));
        assert!(
            labels
                .iter()
                .any(|text| text.contains("visible unconfirmed prompt")),
            "surviving LocalUnconfirmed row must render its prompt text, got {labels:?}"
        );
    }

    #[test]
    fn retained_transcript_skips_rebuild_and_anchored_layout_on_idle_and_composer_typing() {
        let items = seeded_turns(25);
        let (mut runtime, _handle) = frame_cost::live_runtime(&items);
        let shortcuts = crate::settings::KeyboardShortcuts::default();
        let renderer = crate::app::tests::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, 600.0));

        let retained_start = super::transcript_subtree_retained_builds();
        let layout_start = super::transcript_subtree_layout_builds();
        let anchored_start = scroll::anchored_layouts();

        // Initial mount builds and lays out the transcript once.
        let mut tree = {
            let mut elem = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
            let mut tree = Tree::new(&elem);
            let _ = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
            tree
        };
        assert_eq!(
            super::transcript_subtree_retained_builds() - retained_start,
            1
        );
        assert_eq!(super::transcript_subtree_layout_builds() - layout_start, 1);
        assert_eq!(scroll::anchored_layouts() - anchored_start, 1);

        // Idle frames AND composer typing in the SAME chat pane must cause
        // ZERO retained rebuilds, ZERO layout builds, and ZERO Anchored::layout calls!
        let retained_before = super::transcript_subtree_retained_builds();
        let layout_before = super::transcript_subtree_layout_builds();
        let anchored_before = scroll::anchored_layouts();
        for ch in "hello world from composer typing".chars() {
            runtime
                .composer
                .perform(text_editor::Action::Edit(text_editor::Edit::Insert(ch)));
            let mut next = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
            tree.diff(next.as_widget_mut());
            let _ = next.as_widget_mut().layout(&mut tree, &renderer, &limits);
        }
        assert_eq!(
            super::transcript_subtree_retained_builds(),
            retained_before,
            "composer typing must not rebuild retained transcript shell"
        );
        assert_eq!(
            super::transcript_subtree_layout_builds(),
            layout_before,
            "composer typing must not invoke retained transcript layout builder"
        );
        assert_eq!(
            scroll::anchored_layouts(),
            anchored_before,
            "composer typing must skip Anchored::layout completely"
        );
    }

    #[test]
    fn retained_transcript_scroll_mounts_newly_visible_rows_via_wheel_and_operate() {
        use iced::advanced::{Shell, clipboard, widget::operation};
        use iced::{Event, Point, Rectangle, mouse};

        let items = seeded_turns(60);
        let (runtime, _handle) = frame_cost::live_runtime(&items);
        let shortcuts = crate::settings::KeyboardShortcuts::default();
        let renderer = crate::app::tests::headless_renderer();
        let size = iced::Size::new(720.0, 500.0);
        let limits = layout::Limits::new(iced::Size::ZERO, size);
        let viewport = Rectangle::with_size(size);

        let mut elem = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
        let mut tree = Tree::new(&elem);
        let mut node = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);

        // Initially anchored at the end (turn 59 visible, turn 0 offscreen).
        let mounted_texts =
            |elem: &mut Element<'_, Message>, tree: &mut Tree, node: &layout::Node| {
                crate::app::chat_ui::test_support::operated(
                    elem,
                    tree,
                    node,
                    &renderer,
                    crate::app::chat_ui::test_support::Prose::default(),
                )
                .0
            };

        let initial_labels = mounted_texts(&mut elem, &mut tree, &node);
        assert!(
            initial_labels
                .iter()
                .any(|t| t.contains("Answer for turn 59")),
            "initial bottom view should show turn 59, got {} texts",
            initial_labels.len()
        );
        assert!(
            !initial_labels
                .iter()
                .any(|t| t.contains("Prompt for turn 0")),
            "turn 0 should start evicted offscreen"
        );

        // 1. Wheel scroll upward inside retained transcript without calling view():
        // once scrolling crosses the overscan boundary, Anchored::update invalidates
        // layout and RetainedSubtree runs build_layout to mount newly visible rows.
        let retained_before = super::transcript_subtree_retained_builds();
        let layout_before = super::transcript_subtree_layout_builds();
        let mut messages = Vec::new();
        for _ in 0..20 {
            let mut shell = Shell::new(&mut messages);
            elem.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(mouse::Event::WheelScrolled {
                    delta: mouse::ScrollDelta::Pixels { x: 0.0, y: 200.0 },
                }),
                iced::advanced::Layout::new(&node),
                mouse::Cursor::Available(Point::new(360.0, 250.0)),
                &renderer,
                &mut clipboard::Null,
                &mut shell,
                &viewport,
            );
            if shell.is_layout_invalid() {
                node = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
            }
        }
        assert_eq!(
            super::transcript_subtree_retained_builds(),
            retained_before,
            "wheel scrolling must not rebuild the retained shell"
        );
        assert!(
            super::transcript_subtree_layout_builds() > layout_before,
            "wheel scrolling across overscan must trigger retained layout to mount new rows"
        );

        // 2. Programmatic scroll_to / snap_to via operate() (e.g., Home / Find)
        // must immediately mark RetainedSubtree stale via operation::invalidate_layout
        // so the very next layout mounts turn 0!
        let layout_before_op = super::transcript_subtree_layout_builds();
        let mut snap_top = operation::scrollable::snap_to::<()>(
            card_control_id(runtime.target.card, "chat-transcript"),
            operation::scrollable::RelativeOffset {
                x: None,
                y: Some(1.0),
            },
        );
        elem.as_widget_mut().operate(
            &mut tree,
            iced::advanced::Layout::new(&node),
            &renderer,
            &mut snap_top,
        );
        node = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
        assert!(
            super::transcript_subtree_layout_builds() > layout_before_op,
            "operate(snap_to) must mark RetainedSubtree stale for immediate relayout"
        );
        let top_labels = mounted_texts(&mut elem, &mut tree, &node);
        assert!(
            top_labels.iter().any(|t| t.contains("Prompt for turn 0")),
            "snap_to top inside retained transcript must mount turn 0, got {} texts",
            top_labels.len()
        );
    }

    #[test]
    fn retained_transcript_streaming_pane_one_leaves_sibling_pane_two_untouched() {
        let items1 = seeded_turns(20);
        let items2 = seeded_turns(20);
        let (mut rt1, handle1) = frame_cost::live_runtime(&items1);
        let (rt2, _handle2) = frame_cost::live_runtime(&items2);
        let shortcuts = crate::settings::KeyboardShortcuts::default();
        let renderer = crate::app::tests::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, 600.0));

        let mut t1 = {
            let mut e1 = super::super::tests::view_with(&rt1, &shortcuts, 720.0);
            let mut t1 = Tree::new(&e1);
            let _ = e1.as_widget_mut().layout(&mut t1, &renderer, &limits);
            t1
        };
        let mut t2 = {
            let mut e2 = super::super::tests::view_with(&rt2, &shortcuts, 720.0);
            let mut t2 = Tree::new(&e2);
            let _ = e2.as_widget_mut().layout(&mut t2, &renderer, &limits);
            t2
        };

        // Stream 10 chunks into Pane 1 while Pane 2 stays mounted and idle.
        for chunk in 0..10 {
            publish_runtime(&mut rt1, &handle1, |snapshot| {
                let last = Arc::make_mut(snapshot.items.last_mut().unwrap());
                if let ItemContent::Text { text, .. } = &mut last.content {
                    text.push_str(&format!(" chunk-{chunk}"));
                }
            });

            // Re-view + diff + layout Pane 1: must rebuild + lay out once.
            let p1_retained = super::transcript_subtree_retained_builds();
            let p1_layout = super::transcript_subtree_layout_builds();
            let p1_anchored = scroll::anchored_layouts();
            let mut next1 = super::super::tests::view_with(&rt1, &shortcuts, 720.0);
            t1.diff(next1.as_widget_mut());
            let _ = next1.as_widget_mut().layout(&mut t1, &renderer, &limits);
            assert_eq!(super::transcript_subtree_retained_builds() - p1_retained, 1);
            assert_eq!(super::transcript_subtree_layout_builds() - p1_layout, 1);
            assert_eq!(scroll::anchored_layouts() - p1_anchored, 1);

            // Re-view + diff + layout sibling Pane 2: ZERO rebuilds, ZERO layouts!
            let p2_retained = super::transcript_subtree_retained_builds();
            let p2_layout = super::transcript_subtree_layout_builds();
            let p2_anchored = scroll::anchored_layouts();
            let mut next2 = super::super::tests::view_with(&rt2, &shortcuts, 720.0);
            t2.diff(next2.as_widget_mut());
            let _ = next2.as_widget_mut().layout(&mut t2, &renderer, &limits);
            assert_eq!(
                super::transcript_subtree_retained_builds(),
                p2_retained,
                "streaming in Pane 1 must not rebuild sibling Pane 2 transcript"
            );
            assert_eq!(
                super::transcript_subtree_layout_builds(),
                p2_layout,
                "streaming in Pane 1 must not lay out sibling Pane 2 transcript"
            );
            assert_eq!(
                scroll::anchored_layouts(),
                p2_anchored,
                "streaming in Pane 1 must skip Anchored::layout on sibling Pane 2"
            );
        }
    }

    #[test]
    fn retained_transcript_invalidates_on_state_changes_subagent_switch_history_and_park() {
        let items = seeded_turns(12);
        let (mut runtime, handle) = frame_cost::live_runtime(&items);
        let shortcuts = crate::settings::KeyboardShortcuts::default();
        let renderer = crate::app::tests::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, 600.0));

        let step = |runtime: &Runtime, tree: &mut Tree, width: f32, lim: &layout::Limits| {
            let mut elem = super::super::tests::view_with(runtime, &shortcuts, width);
            tree.diff(elem.as_widget_mut());
            elem.as_widget_mut().layout(tree, &renderer, lim)
        };

        let mut tree = {
            let mut elem = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
            let mut tree = Tree::new(&elem);
            let _ = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
            tree
        };

        // 1. Fold/unfold tool strip invalidates transcript.
        let before = super::transcript_subtree_retained_builds();
        let turn_key = runtime.turns[11].key.clone();
        runtime.ensure_disclosure_synced();
        runtime.opened.edit().insert(turn_key.clone(), true);
        runtime.note_disclosure_turn(turn_key);
        let _ = step(&runtime, &mut tree, 720.0, &limits);
        assert_eq!(super::transcript_subtree_retained_builds() - before, 1);

        // 2. Find query invalidates transcript.
        let before = super::transcript_subtree_retained_builds();
        runtime.find = Some("Answer for turn 11".into());
        runtime
            .find_matches
            .edit()
            .insert(runtime.turns[11].key.clone());
        let _ = step(&runtime, &mut tree, 720.0, &limits);
        assert_eq!(super::transcript_subtree_retained_builds() - before, 1);

        // 3. Syntax theme change invalidates transcript.
        let before = super::transcript_subtree_retained_builds();
        runtime.syntax_theme = crate::settings::SyntaxTheme::SolarizedDark;
        let _ = step(&runtime, &mut tree, 720.0, &limits);
        assert_eq!(super::transcript_subtree_retained_builds() - before, 1);

        // 4. Width / Limits change re-runs layout cleanly.
        let before_layout = super::transcript_subtree_layout_builds();
        let narrow = layout::Limits::new(iced::Size::ZERO, iced::Size::new(520.0, 600.0));
        let _ = step(&runtime, &mut tree, 520.0, &narrow);
        assert_eq!(super::transcript_subtree_layout_builds() - before_layout, 1);

        // 5. History prepend invalidates transcript.
        let before = super::transcript_subtree_retained_builds();
        publish_runtime(&mut runtime, &handle, |snapshot| {
            snapshot.items.insert(
                0,
                Arc::new(text_item(
                    "earlier-0",
                    chat::Role::User,
                    "Earlier history message",
                    100,
                )),
            );
        });
        let _ = step(&runtime, &mut tree, 520.0, &narrow);
        assert_eq!(super::transcript_subtree_retained_builds() - before, 1);

        // 6. Programmatic scroll_memory request_edge invalidates transcript so
        // Anchored::layout runs.
        let before = super::transcript_subtree_retained_builds();
        runtime
            .scroll_memory
            .request_edge(None, scroll::Edge::Start);
        let _ = step(&runtime, &mut tree, 520.0, &narrow);
        assert_eq!(super::transcript_subtree_retained_builds() - before, 1);

        // 7. Subagent switch: Main -> Subagent (Live) -> Main (Retained) preserves
        // tree identity and returns to 0 rebuilds on steady frames!
        publish_runtime(&mut runtime, &handle, |snapshot| {
            snapshot.subagents.push(chat::Subagent {
                id: "sub-1".into(),
                kind: "Researcher".into(),
                description: "Inspect code".into(),
                model: None,
                status: chat::ToolStatus::Succeeded,
                waiting: false,
                detail: String::new(),
                background: false,
                items: vec![Arc::new(text_item(
                    "sub-a1",
                    chat::Role::Assistant,
                    "Subagent result",
                    200_000,
                ))],
            });
        });
        runtime.selected_subagent = Some("sub-1".into());
        let _ = step(&runtime, &mut tree, 520.0, &narrow);

        runtime.selected_subagent = None;
        let before_back = super::transcript_subtree_retained_builds();
        let _ = step(&runtime, &mut tree, 520.0, &narrow);
        assert_eq!(
            super::transcript_subtree_retained_builds() - before_back,
            1,
            "returning from subagent to main rebuilds retained shell once"
        );
        let settled = super::transcript_subtree_retained_builds();
        let settled_layout = super::transcript_subtree_layout_builds();
        let _ = step(&runtime, &mut tree, 520.0, &narrow);
        assert_eq!(super::transcript_subtree_retained_builds(), settled);
        assert_eq!(super::transcript_subtree_layout_builds(), settled_layout);

        // 8. VirtualStrip parking (`release_parked`) releases the retained subtree
        // and forces a clean rebuild on remount even with identical key!
        assert!(
            cagents_ui_kit::retained_subtree::release_parked(&mut tree),
            "parking must release gated presentation state inside RetainedSubtree"
        );
        let before_unpark = super::transcript_subtree_retained_builds();
        let before_unpark_layout = super::transcript_subtree_layout_builds();
        let _ = step(&runtime, &mut tree, 520.0, &narrow);
        assert_eq!(
            super::transcript_subtree_retained_builds() - before_unpark,
            1,
            "remount after release_parked must rebuild even with unchanged key"
        );
        assert_eq!(
            super::transcript_subtree_layout_builds() - before_unpark_layout,
            1
        );
        // Steady state after remount returns to 0 rebuilds.
        let after_unpark = super::transcript_subtree_retained_builds();
        let _ = step(&runtime, &mut tree, 520.0, &narrow);
        assert_eq!(super::transcript_subtree_retained_builds(), after_unpark);
    }

    #[test]
    fn retained_transcript_invalidates_on_edit_and_page_preview_versions() {
        let items = seeded_turns(6);
        let (mut runtime, _handle) = frame_cost::live_runtime(&items);
        let shortcuts = crate::settings::KeyboardShortcuts::default();
        let renderer = crate::app::tests::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, 600.0));

        let mut tree = {
            let mut elem = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
            let mut tree = Tree::new(&elem);
            let _ = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
            tree
        };

        // Simulating presentation_revision bump (e.g. MarkdownPrepared / LocalPromptPrepared)
        // invalidates retained transcript!
        let before = super::transcript_subtree_retained_builds();
        runtime.presentation_revision = runtime.presentation_revision.wrapping_add(1);
        runtime.dirty_transcript_items.borrow_mut().mark_all();
        {
            let mut next = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
            tree.diff(next.as_widget_mut());
            let _ = next.as_widget_mut().layout(&mut tree, &renderer, &limits);
        }
        assert_eq!(super::transcript_subtree_retained_builds() - before, 1);

        // Closing activity status change (e.g. idle -> busy "Thinking" -> "Responding")
        // must invalidate retained transcript even while turn count is unchanged.
        let before = super::transcript_subtree_retained_builds();
        Arc::make_mut(&mut runtime.snapshot).busy = true;
        {
            let mut next = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
            tree.diff(next.as_widget_mut());
            let _ = next.as_widget_mut().layout(&mut tree, &renderer, &limits);
        }
        assert_eq!(super::transcript_subtree_retained_builds() - before, 1);
    }

    #[test]
    fn retained_transcript_a11y_and_find_operate_match_live_transcript() {
        use iced::advanced::widget::operation;
        use iced::{Rectangle, Vector, mouse};

        let items = seeded_turns(10);
        let (runtime, _handle) = frame_cost::live_runtime(&items);
        let shortcuts = crate::settings::KeyboardShortcuts::default();
        let renderer = crate::app::tests::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, 600.0));

        // Frame 1 (fresh) vs Frame 2 (retained fast-path) must produce identical
        // layout bounds, identical a11y trees, and identical scrollable
        // operation reachability!
        let mut first = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
        let mut tree = Tree::new(&first);
        let node1 = first.as_widget_mut().layout(&mut tree, &renderer, &limits);

        let summarize_a11y = |elem: &Element<'_, Message>, tree: &Tree, node: &layout::Node| {
            let a11y = elem.as_widget().a11y_nodes(
                iced::advanced::Layout::new(node),
                tree,
                mouse::Cursor::Unavailable,
            );
            a11y.root()
                .iter()
                .chain(a11y.children())
                .map(|n| {
                    (
                        n.node().role(),
                        n.node().label().map(str::to_owned),
                        n.node().bounds(),
                    )
                })
                .collect::<Vec<_>>()
        };

        let a11y_fresh = summarize_a11y(&first, &tree, &node1);

        // Unchanged second frame takes the RetainedSubtree O(1) fast path.
        let retained_before = super::transcript_subtree_retained_builds();
        let layout_before = super::transcript_subtree_layout_builds();
        let mut second = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
        tree.diff(second.as_widget_mut());
        let node2 = second.as_widget_mut().layout(&mut tree, &renderer, &limits);
        assert_eq!(super::transcript_subtree_retained_builds(), retained_before);
        assert_eq!(super::transcript_subtree_layout_builds(), layout_before);
        assert_eq!(node2.bounds(), node1.bounds());

        let a11y_retained = summarize_a11y(&second, &tree, &node2);
        assert_eq!(
            a11y_retained, a11y_fresh,
            "retained transcript a11y_nodes must match fresh layout identically"
        );

        // Operating on the retained frame reaches the chat-transcript scrollable
        // inside the hidden RetainedSubtree Tree.
        struct FindScrollable {
            target_id: iced::widget::Id,
            found: bool,
        }
        impl iced::advanced::widget::Operation for FindScrollable {
            fn traverse(
                &mut self,
                operate: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation),
            ) {
                operate(self);
            }
            fn scrollable(
                &mut self,
                id: Option<&iced::widget::Id>,
                _: Rectangle,
                _: Rectangle,
                _: Vector,
                _: &mut dyn operation::Scrollable,
            ) {
                if id == Some(&self.target_id) {
                    self.found = true;
                }
            }
        }
        let mut probe = FindScrollable {
            target_id: card_control_id(runtime.target.card, "chat-transcript"),
            found: false,
        };
        second.as_widget_mut().operate(
            &mut tree,
            iced::advanced::Layout::new(&node2),
            &renderer,
            &mut probe,
        );
        assert!(
            probe.found,
            "operate() must reach chat-transcript scrollable inside RetainedSubtree"
        );
    }

    #[test]
    fn retained_transcript_preserves_scroll_and_subtree_when_toggling_find_changes_and_plan() {
        use iced::{Event, Point, Rectangle, mouse};

        let items = seeded_turns(30);
        let (mut runtime, _handle) = frame_cost::live_runtime(&items);
        let shortcuts = crate::settings::KeyboardShortcuts::default();
        let renderer = crate::app::tests::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, 520.0));
        let viewport = Rectangle::with_size(iced::Size::new(720.0, 520.0));

        let mut tree = Tree::empty();
        let render = |runtime: &Runtime, tree: &mut Tree| -> layout::Node {
            let mut elem = super::super::tests::view_with(runtime, &shortcuts, 720.0);
            if matches!(tree.state, iced::advanced::widget::tree::State::None)
                && tree.children.is_empty()
            {
                *tree = Tree::new(&elem);
            } else {
                tree.diff(elem.as_widget_mut());
            }
            elem.as_widget_mut().layout(tree, &renderer, &limits)
        };

        let node = render(&runtime, &mut tree);

        // Scroll up off the bottom so Scrollable holds a non-bottom offset.
        {
            let mut elem = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
            let mut clipboard = iced::advanced::clipboard::Null;
            let mut messages = Vec::new();
            let mut shell = iced::advanced::Shell::new(&mut messages);
            let event = Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Pixels { x: 0.0, y: 240.0 },
            });
            elem.as_widget_mut().update(
                &mut tree,
                &event,
                iced::advanced::Layout::new(&node),
                mouse::Cursor::Available(Point::new(360.0, 220.0)),
                &renderer,
                &mut clipboard,
                &mut shell,
                &viewport,
            );
            if shell.is_layout_invalid() {
                let _ = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
            }
        }
        let scrolled_before = runtime.observed_scroll.borrow()[&None];
        assert!(
            !scrolled_before.at_bottom(),
            "wheel scroll must move transcript off bottom before toggling chrome"
        );
        let saved_top = scrolled_before.from_top;

        // Open Find, Changes, and Plan above the transcript, then close them.
        // Because the transcript stays pinned at fixed sibling slot 1, its
        // RetainedSubtree / Scrollable state must never be destroyed or reset.
        runtime.find = Some(String::new());
        let _ = render(&runtime, &mut tree);
        let after_find_open = runtime.observed_scroll.borrow()[&None];
        assert!(
            !after_find_open.at_bottom(),
            "opening Find must not destroy RetainedSubtree or reset scroll to bottom"
        );
        assert!(
            (after_find_open.from_top - saved_top).abs() < 60.0,
            "opening Find must preserve scroll offset (before={saved_top}, after={})",
            after_find_open.from_top
        );

        runtime.changes.open = true;
        Arc::make_mut(&mut runtime.snapshot).plan = vec![chat::PlanStep {
            text: "Verify fixed transcript slot".into(),
            status: chat::PlanState::Active,
        }];
        let _ = render(&runtime, &mut tree);
        assert!(
            !runtime.observed_scroll.borrow()[&None].at_bottom(),
            "opening Changes and Plan must not reset scroll to bottom"
        );

        runtime.find = None;
        runtime.changes.open = false;
        Arc::make_mut(&mut runtime.snapshot).plan.clear();
        let _ = render(&runtime, &mut tree);
        let after_close = runtime.observed_scroll.borrow()[&None];
        assert!(
            !after_close.at_bottom(),
            "closing Find/Changes/Plan must preserve scroll position"
        );
        assert!(
            (after_close.from_top - saved_top).abs() < 60.0,
            "closing Find/Changes/Plan must stay near original scroll offset (before={saved_top}, after={})",
            after_close.from_top
        );
    }

    #[test]
    fn retained_transcript_invalidates_when_local_prompt_flow_completes() {
        let items = seeded_turns(2);
        let (mut runtime, _handle) = frame_cost::live_runtime(&items);
        let shortcuts = crate::settings::KeyboardShortcuts::default();
        let renderer = crate::app::tests::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, 520.0));

        // Seed a >2048-byte prepared LocalPrompt in `queued` so `local_prompt_view`
        // renders it through `selectable_prose::flow_source`.
        let long_text = "Queued long local prompt line for flow layout testing.\n".repeat(60);
        assert!(long_text.len() > 2048);
        let queued = Queued {
            automatic_account: false,
            prompt: prompt::LocalPrompt::new(long_text.clone(), Vec::new()),
            resolved_text: long_text,
            model: None,
            expected_permission: None,
            device_draft_recipe: None,
            unnamed_arguments: None,
            draft: runtime.session.clone(),
            shared_source: None,
            chosen: (None, None),
            since: None,
            rechecking: false,
            admission: None,
        };
        let source = queued.prompt.source.clone();
        runtime.queued = Some(queued);
        let (run, ready) = preparation::local_reply_for_test(&mut runtime);
        let prepared = runtime
            .preparation
            .accept_local(runtime.target, run, &source, ready)
            .expect("prepare long local prompt");
        prepared.install_local(&mut runtime.queued.as_mut().unwrap().prompt.presentation);

        let mut tree = {
            let mut elem = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
            let mut tree = Tree::new(&elem);
            let _ = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
            tree
        };

        // Steady frame skips rebuild.
        let steady_before = super::transcript_subtree_retained_builds();
        {
            let mut elem = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
            tree.diff(elem.as_widget_mut());
            let _ = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
        }
        assert_eq!(super::transcript_subtree_retained_builds(), steady_before);

        // Verify the >2048-byte local prompt registered a real flow_layout
        // entry and that completing it (as Action::FlowReady does via
        // `local.presentation.flow.find(request.id)` -> `presentation.revision += 1`)
        // invalidates RetainedSubtree.
        {
            let queued = runtime.queued.as_mut().unwrap();
            assert!(
                queued.prompt.presentation.flow.complete_fixture(),
                "rendering >2048-byte local prompt must register and complete a flow entry"
            );
            queued.prompt.presentation.revision =
                queued.prompt.presentation.revision.wrapping_add(1);
        }

        let before_retained = super::transcript_subtree_retained_builds();
        let before_layout = super::transcript_subtree_layout_builds();
        {
            let mut elem = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
            tree.diff(elem.as_widget_mut());
            let _ = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
        }
        assert_eq!(
            super::transcript_subtree_retained_builds() - before_retained,
            1,
            "LocalPrompt flow completion must invalidate RetainedSubtree"
        );
        assert_eq!(super::transcript_subtree_layout_builds() - before_layout, 1);
    }

    #[test]
    fn retained_transcript_invalidates_on_failure_copy_feedback_and_reset_controls_while_hitting_fast_path_when_idle()
     {
        let items = seeded_turns(4);
        let (mut runtime, handle) = frame_cost::live_runtime(&items);
        publish_runtime(&mut runtime, &handle, |snapshot| {
            snapshot.error = Some("429 Too Many Requests: rate limit reached".into());
        });
        assert!(
            !runtime.failure_ui.incidents.is_empty(),
            "publishing a provider error must create a failure incident"
        );
        let incident_key = runtime.failure_ui.incidents[0].key.clone();

        let shortcuts = crate::settings::KeyboardShortcuts::default();
        let renderer = crate::app::tests::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, 520.0));

        fn view_with_resets<'a>(
            runtime: &'a Runtime,
            shortcuts: &crate::settings::KeyboardShortcuts,
            resets: Option<crate::app::account_ui::resets::Controls>,
        ) -> Element<'a, Message> {
            runtime.view_with_resets(
                None,
                false,
                true,
                crate::settings::AccountUsageDisplay::default(),
                crate::settings::ComposerStatusBar::default(),
                shortcuts,
                720.0,
                520.0,
                0.0,
                Place::default(),
                true,
                None,
                vec![],
                None,
                resets,
                true,
                None,
                MissingCliAction::OpenAccounts,
                false,
                false,
                None,
                true,
                None,
                vec![],
                None,
                1.0,
                None,
            )
        }

        let controls_a = crate::app::account_ui::resets::Controls::test_fixture(None, 1.0, None);
        let mut tree = {
            let mut elem = view_with_resets(&runtime, &shortcuts, Some(controls_a.clone()));
            let mut tree = Tree::new(&elem);
            let _ = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
            tree
        };

        // Idle frames and composer typing MUST hit the O(1) fast path even when
        // `has_incidents == true`.
        let retained_before = super::transcript_subtree_retained_builds();
        let layout_before = super::transcript_subtree_layout_builds();
        let anchored_before = scroll::anchored_layouts();
        let fast_before = runtime.transcript_memo.borrow().fast_hits;
        runtime
            .composer
            .perform(iced::widget::text_editor::Action::Edit(
                iced::widget::text_editor::Edit::Insert('x'),
            ));
        {
            let mut elem = view_with_resets(&runtime, &shortcuts, Some(controls_a.clone()));
            tree.diff(elem.as_widget_mut());
            let _ = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
        }
        assert_eq!(
            super::transcript_subtree_retained_builds(),
            retained_before,
            "idle frame with incidents must not rebuild RetainedSubtree"
        );
        assert_eq!(super::transcript_subtree_layout_builds(), layout_before);
        assert_eq!(scroll::anchored_layouts(), anchored_before);
        assert!(
            runtime.transcript_memo.borrow().fast_hits > fast_before,
            "has_incidents == true must hit TranscriptMemo O(1) fast path when unchanged"
        );

        // CopyKey::Failure feedback set and cleared must invalidate RetainedSubtree.
        let before = super::transcript_subtree_retained_builds();
        let _ = runtime.tell_copy(text_copy::CopyKey::Failure(incident_key), None);
        {
            let mut elem = view_with_resets(&runtime, &shortcuts, Some(controls_a.clone()));
            tree.diff(elem.as_widget_mut());
            let _ = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
        }
        assert_eq!(
            super::transcript_subtree_retained_builds() - before,
            1,
            "CopyKey::Failure feedback must invalidate RetainedSubtree"
        );

        let before = super::transcript_subtree_retained_builds();
        runtime.copy_feedback = None;
        {
            let mut elem = view_with_resets(&runtime, &shortcuts, Some(controls_a.clone()));
            tree.diff(elem.as_widget_mut());
            let _ = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
        }
        assert_eq!(
            super::transcript_subtree_retained_builds() - before,
            1,
            "clearing CopyKey::Failure feedback must invalidate RetainedSubtree"
        );

        // Controls confirmation/window/feedback changes must change
        // Controls::fingerprint() and invalidate RetainedSubtree.
        let controls_confirm =
            crate::app::account_ui::resets::Controls::test_fixture(Some("chat"), 1.0, None);
        assert_ne!(controls_a.fingerprint(), controls_confirm.fingerprint());
        let before = super::transcript_subtree_retained_builds();
        {
            let mut elem = view_with_resets(&runtime, &shortcuts, Some(controls_confirm.clone()));
            tree.diff(elem.as_widget_mut());
            let _ = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
        }
        assert_eq!(
            super::transcript_subtree_retained_builds() - before,
            1,
            "reset Controls confirmation must invalidate RetainedSubtree"
        );

        let controls_feedback = crate::app::account_ui::resets::Controls::test_fixture(
            None,
            0.25,
            Some(crate::account::resets::ConsumeStatus::Reset),
        );
        assert_ne!(
            controls_confirm.fingerprint(),
            controls_feedback.fingerprint()
        );
        let before = super::transcript_subtree_retained_builds();
        {
            let mut elem = view_with_resets(&runtime, &shortcuts, Some(controls_feedback));
            tree.diff(elem.as_widget_mut());
            let _ = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
        }
        assert_eq!(
            super::transcript_subtree_retained_builds() - before,
            1,
            "reset Controls window/feedback change must invalidate RetainedSubtree"
        );
    }

    #[test]
    fn retained_transcript_invalidates_on_local_prompt_swap() {
        let items = seeded_turns(2);
        let (mut runtime, _handle) = frame_cost::live_runtime(&items);
        let shortcuts = crate::settings::KeyboardShortcuts::default();
        let renderer = crate::app::tests::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, 520.0));

        let make_queued = |runtime: &Runtime, text: &str| Queued {
            automatic_account: false,
            prompt: prompt::LocalPrompt::new(text.into(), Vec::new()),
            resolved_text: text.into(),
            model: None,
            expected_permission: None,
            device_draft_recipe: None,
            unnamed_arguments: None,
            draft: runtime.session.clone(),
            shared_source: None,
            chosen: (None, None),
            since: None,
            rechecking: false,
            admission: None,
        };

        runtime.queued = Some(make_queued(&runtime, "First queued prompt"));
        let mut tree = {
            let mut elem = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
            let mut tree = Tree::new(&elem);
            let _ = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
            tree
        };

        // Replacing queued LocalPrompt with a freshly allocated LocalPrompt
        // has a distinct monotonic LocalSource::id (immune to Arc address ABA)
        // and must invalidate RetainedSubtree.
        let before = super::transcript_subtree_retained_builds();
        runtime.queued = None;
        runtime.queued = Some(make_queued(&runtime, "Second queued prompt"));
        {
            let mut elem = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
            tree.diff(elem.as_widget_mut());
            let _ = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
        }
        assert_eq!(
            super::transcript_subtree_retained_builds() - before,
            1,
            "replacing queued LocalPrompt must invalidate RetainedSubtree"
        );

        // A held message comes to say why it waits, and nothing else moves.
        let hold = |runtime: &Runtime, reason| {
            super::super::super::held_first_send::Hold::for_test(runtime.session.clone(), reason)
        };
        let waiting = hold(&runtime, None);
        runtime.queued.as_mut().unwrap().admission = Some(waiting);
        {
            let mut elem = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
            tree.diff(elem.as_widget_mut());
            let _ = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
        }
        let before = super::transcript_subtree_retained_builds();
        let explained = hold(&runtime, Some("This channel is taking a while to load."));
        runtime.queued.as_mut().unwrap().admission = Some(explained);
        {
            let mut elem = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
            tree.diff(elem.as_widget_mut());
            let _ = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
        }
        assert_eq!(
            super::transcript_subtree_retained_builds() - before,
            1,
            "a held message's new reason must invalidate RetainedSubtree"
        );
    }

    #[test]
    fn retained_transcript_smooth_wheel_glide_mounts_newly_visible_rows_across_redraws() {
        use iced::{Event, Point, Rectangle, mouse, window};
        use std::time::{Duration, Instant};

        let items = seeded_turns(40);
        let (runtime, _handle) = frame_cost::live_runtime(&items);
        let shortcuts = crate::settings::KeyboardShortcuts::default();
        let renderer = crate::app::tests::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, 400.0));
        let viewport = Rectangle::with_size(iced::Size::new(720.0, 400.0));

        let mut elem = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
        let mut tree = Tree::new(&elem);
        let mut node = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);

        let visible_prose =
            |elem: &mut Element<'_, Message>, tree: &mut Tree, node: &layout::Node| {
                let mut probe = super::super::test_support::Prose::default();
                elem.as_widget_mut().operate(
                    tree,
                    iced::advanced::Layout::new(node),
                    &renderer,
                    &mut probe,
                );
                probe.0
            };

        let initial_prose = visible_prose(&mut elem, &mut tree, &node);
        assert!(
            initial_prose
                .iter()
                .any(|t| t.contains("Answer for turn 39")),
            "initial bottom viewport should mount tail turn 39"
        );
        assert!(
            !initial_prose
                .iter()
                .any(|t| t.contains("Answer for turn 20")),
            "turn 20 should start outside bottom overscan"
        );

        // Start a smooth wheel glide (#8043) upward using ScrollDelta::Lines and
        // advance it across RedrawRequested animation frames until it crosses
        // the overscan window and mounts earlier turns.
        let mut clipboard = iced::advanced::clipboard::Null;
        let mut now = Instant::now();
        let mut relayouts = 0usize;
        for step in 0..24 {
            let event = if step % 3 == 0 {
                Event::Mouse(mouse::Event::WheelScrolled {
                    delta: mouse::ScrollDelta::Lines { x: 0.0, y: 12.0 },
                })
            } else {
                now += Duration::from_millis(32);
                Event::Window(window::Event::RedrawRequested(now))
            };
            let mut messages = Vec::new();
            let mut shell = iced::advanced::Shell::new(&mut messages);
            elem.as_widget_mut().update(
                &mut tree,
                &event,
                iced::advanced::Layout::new(&node),
                mouse::Cursor::Available(Point::new(360.0, 200.0)),
                &renderer,
                &mut clipboard,
                &mut shell,
                &viewport,
            );
            if shell.is_layout_invalid() {
                relayouts += 1;
                node = elem.as_widget_mut().layout(&mut tree, &renderer, &limits);
            }
        }
        assert!(
            relayouts > 0,
            "smooth wheel glide crossing overscan must invalidate RetainedSubtree layout"
        );
        let after_prose = visible_prose(&mut elem, &mut tree, &node);
        assert!(
            after_prose
                .iter()
                .any(|t| (0..=28).any(|i| t.contains(&format!("Answer for turn {i}")))),
            "smooth wheel glide must mount earlier turns inside RetainedSubtree, saw: {:?}",
            after_prose.iter().take(6).collect::<Vec<_>>()
        );
    }

    #[test]
    fn coordinating_turn_hits_fast_path_on_second_frame_with_catalogs() {
        let items = vec![
            text_item("p-0", chat::Role::User, "Start neon2", 10_000),
            tool_item(
                "t-0",
                "cagents agent spawn --provider agy --model gemini-4-neon-xhigh --name neon2 'check'",
                11_000,
            ),
            text_item("a-0", chat::Role::Assistant, "Started.", 12_000),
        ];
        let (runtime, _handle) = frame_cost::live_runtime(&items);
        let mut by_provider = std::collections::BTreeMap::new();
        by_provider.insert(
            crate::agent::Provider::Antigravity,
            vec![chat::Model {
                id: "gemini-4-neon".into(),
                label: "Gemini 4 Neon".into(),
                reasoning: vec!["xhigh".into()],
            }],
        );
        runtime
            .model_catalogs
            .replace(Arc::new(super::model_picker::ModelCatalogs::new(
                1,
                by_provider,
            )));
        let shortcuts = crate::settings::KeyboardShortcuts::default();
        let renderer = crate::app::tests::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, 600.0));

        // Frame 1 populates the coordinating turn and records catalog version 1.
        let mut elem1 = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
        let mut tree = Tree::new(&elem1);
        let _ = elem1.as_widget_mut().layout(&mut tree, &renderer, &limits);
        assert_eq!(runtime.transcript_memo.borrow().turn_rebuilds, 1);
        assert_eq!(runtime.transcript_memo.borrow().fast_hits, 0);

        // Frame 2 with unchanged catalogs must hit the O(1) fast path without
        // rebuilding the coordinating turn a second time.
        let mut elem2 = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
        tree.diff(elem2.as_widget_mut());
        let _ = elem2.as_widget_mut().layout(&mut tree, &renderer, &limits);
        assert_eq!(runtime.transcript_memo.borrow().turn_rebuilds, 1);
        assert_eq!(runtime.transcript_memo.borrow().fast_hits, 1);
    }

    #[test]
    fn changing_chat_font_family_or_size_invalidates_prose_appearance_fingerprint() {
        let theme = cosmic::theme::active();
        let base = design::markdown_settings_with_font(&theme, 14.0, iced::Font::default());
        let larger = design::markdown_settings_with_font(&theme, 18.0, iced::Font::default());
        let serif = design::markdown_settings_with_font(
            &theme,
            14.0,
            design::named_font("Source Serif 4", iced::Font::default()),
        );
        assert_ne!(
            hash_value(&prose::appearance(&base)),
            hash_value(&prose::appearance(&larger)),
            "changing chat font size must invalidate retained prose rows"
        );
        assert_ne!(
            hash_value(&prose::appearance(&base)),
            hash_value(&prose::appearance(&serif)),
            "changing chat font family must invalidate retained prose rows"
        );
    }

    #[test]
    fn closing_activity_row_is_retained_across_unchanged_relayouts_and_invalidates_on_change() {
        let items = seeded_turns(4);
        let (mut runtime, handle) = frame_cost::live_runtime(&items);
        let mut busy = chat::Snapshot::clone(&handle.snapshot());
        busy.busy = true;
        busy.generation += 1;
        handle.publish_delta_snapshot_for_test(busy);
        runtime.refresh();
        let shortcuts = crate::settings::KeyboardShortcuts::default();
        let renderer = crate::app::tests::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, 600.0));
        let theme = cosmic::theme::active();
        let settings = design::markdown_settings(&theme, design::TEXT_TRANSCRIPT);

        // Build the live layout column directly to exercise unchanged relayout
        // without RetainedSubtree short-circuiting Column::layout.
        let built = runtime.main_transcript_descriptors(
            720.0,
            settings,
            true,
            Unloaded::default(),
            false,
            None,
        );
        assert!(
            matches!(built.builds.last(), Some(RowBuild::ClosingActivity)),
            "busy transcript should end with ClosingActivity"
        );
        fn make_col<'a>(
            rt: &'a Runtime,
            built: &TranscriptBuild,
            settings: markdown::Settings,
        ) -> Element<'a, Message> {
            let builds = Rc::clone(&built.builds);
            virtualized::observed_retained_shared_column(
                Rc::clone(&built.descriptors),
                built.stamp,
                Default::default(),
                move |index, revision| {
                    rt.build_transcript_row_built(&builds[index], revision, settings, false, None)
                },
                || {},
                None,
                |_| {},
            )
        }
        let mut col1 = make_col(&runtime, &built, settings);
        let mut tree = Tree::new(&col1);
        let _ = col1.as_widget_mut().layout(&mut tree, &renderer, &limits);

        let rows_before = virtualized::constructed_rows();
        let epoch_before = virtualized::layout_change_epoch();
        let mut col2 = make_col(&runtime, &built, settings);
        let _ = col2.as_widget_mut().layout(&mut tree, &renderer, &limits);
        assert_eq!(
            virtualized::constructed_rows(),
            rows_before,
            "unchanged relayout must retain ClosingActivity without rebuilding it"
        );
        assert_eq!(
            virtualized::layout_change_epoch(),
            epoch_before,
            "unchanged relayout with retained ClosingActivity must stay steady"
        );
        drop(col2);
        drop(col1);

        // Changing busy -> idle replaces ClosingActivity with ClosingCaption and
        // updates the descriptors cleanly.
        let mut idle = chat::Snapshot::clone(&handle.snapshot());
        idle.busy = false;
        idle.finished_at = Some(1_700_000_000_000);
        idle.generation += 1;
        handle.publish_delta_snapshot_for_test(idle);
        runtime.refresh();
        let _ = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
        let built_idle = runtime.main_transcript_descriptors(
            720.0,
            settings,
            true,
            Unloaded::default(),
            false,
            None,
        );
        assert!(
            matches!(
                built_idle.builds.last(),
                Some(RowBuild::ClosingCaption { .. })
            ),
            "settled transcript should end with ClosingCaption"
        );

        // Its Copy names the answer, so an answer rewritten under the same
        // words of the caption draws the row again.
        let mut rewritten = chat::Snapshot::clone(&handle.snapshot());
        *rewritten.items.last_mut().unwrap() = Arc::new(text_item(
            "a-3",
            chat::Role::Assistant,
            "Another answer.",
            42_000,
        ));
        rewritten.generation += 1;
        handle.publish_delta_snapshot_for_test(rewritten);
        runtime.refresh();
        let _ = super::super::tests::view_with(&runtime, &shortcuts, 720.0);
        let built_rewritten = runtime.main_transcript_descriptors(
            720.0,
            settings,
            true,
            Unloaded::default(),
            false,
            None,
        );
        assert_ne!(
            built_idle.descriptors.last().unwrap().revision,
            built_rewritten.descriptors.last().unwrap().revision,
        );
    }
}
