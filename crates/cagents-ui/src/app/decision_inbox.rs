//! Current-host decision queue projection, triage navigation, and strict
//! answer-submission revalidation for native chat requests (#8260).
//!
//! Pending decisions are owned by the live conversation runtime, never by
//! notice acknowledgement: reading a pane retires unread indicators without
//! clearing a live pending decision, mirrored conversations count once in
//! workspace order, unstructured terminal waits remain open-only, and dropped
//! connections retain a `NeedsRefresh` entry until reconnected state confirms
//! whether the decision still awaits an answer.

use super::chat_ui::{AnswerSubmission, Runtime, Target};
use super::*;
use crate::agent::ActivityState;
use std::collections::{HashMap, HashSet};

/// Actions emitted by the inline decision triage bar, and the shortcuts'.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Next,
    /// Goes through every agent to look at, not only those waiting.
    Go(Way),
    Return,
    Dismiss,
    Refresh(Target),
}

/// Where the person was before entering decision triage so they can return
/// cleanly after answering one or more decisions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ReturnTarget {
    pub card: CardId,
    pub title: String,
    pub channel: Option<crate::model::ChannelId>,
    pub worktree: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TriagePhase {
    /// Reviewing the opened decision (or hydrating a previously-hidden chat).
    Reviewing,
    /// This window's answer settled cleanly and no other requests remain here.
    Answered,
    /// Another window or phone settled the decision before we answered.
    AnsweredElsewhere,
    /// The conversation's connection dropped; state needs refreshing.
    NeedsRefresh,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ActiveDecision {
    pub session: TerminalId,
    pub card: CardId,
    /// Request IDs observed while reviewing this decision, used to detect
    /// newly arrived prompts or external retirement.
    pub seen_request_ids: Vec<String>,
    /// Request ID currently being answered by this window.
    pub answering_request_id: Option<String>,
    /// Request ID whose `Command::Answer` acked `Ok(())` before the daemon
    /// published the snapshot removing it, preventing a transient duplicate
    /// count flash.
    pub answered_request_id: Option<String>,
    pub phase: TriagePhase,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TriageState {
    pub origin: Option<ReturnTarget>,
    pub active: ActiveDecision,
}

/// Tracks disconnected pending conversations (`NeedsRefresh`), the cached
/// projected decision queue (for O(1) reads during `view()`), and the active
/// "Next decision" triage flow.
#[derive(Default, Debug)]
pub(super) struct State {
    disconnected_pending: HashMap<TerminalId, ActivityState>,
    cached_queue: DecisionQueue,
    /// Chats that said they wait on the person while `cached_queue` had no
    /// entry for them yet: one on screen counts by its snapshot, which follows
    /// that word a moment later. Should it leave the screen in between, it
    /// counts by its word alone, and nothing it publishes says so.
    uncounted: HashSet<CardId>,
    pub(super) triage: Option<TriageState>,
    /// How many waiting agents the window title last counted.
    pub(super) titled: usize,
    /// How far a [`Way`] through the agents to look at has come, until the
    /// person goes to another pane without it.
    pass: Option<Pass>,
}

/// One walk through the agents to look at.
#[derive(Debug)]
struct Pass {
    /// The pane it last opened.
    card: CardId,
    /// Where it goes on from: what the agent there needed, and the first of
    /// its panes in the sidebar's order. Reading or answering an agent takes
    /// it off the list, and its place still counts.
    place: (Need, CardId),
    /// Whether `card` is an agent waiting for the user that the walk turned
    /// aside to, away from `place`.
    aside: bool,
    /// The conversations it came by while they waited for the user, for as
    /// long as they still do.
    seen: HashSet<TerminalId>,
}

impl State {
    /// The focus moved to `focused`. A walk ends where the person goes
    /// elsewhere by themselves.
    pub(super) fn note_focus_moved(&mut self, focused: Option<CardId>) {
        self.pass.take_if(|pass| Some(pass.card) != focused);
    }

    /// The person sent something to the agent in `card`. Having dealt with
    /// that, they are led to whatever waits for them, also what they passed.
    pub(super) fn note_acted(&mut self, card: CardId) {
        if let Some(pass) = self.pass.as_mut().filter(|pass| pass.card == card) {
            pass.seen.clear();
        }
    }

    /// Records a pending-decision marker when a chat connection drops so the
    /// conversation remains tracked as `NeedsRefresh` until live state returns
    /// or every open card for that conversation closes. Only flips the active
    /// triage bar to `NeedsRefresh` when the triaged `card` itself disconnects.
    pub(super) fn note_disconnected(
        &mut self,
        card: CardId,
        session: TerminalId,
        activity: Option<ActivityState>,
    ) {
        if let Some(activity) = activity {
            self.disconnected_pending
                .entry(session)
                .and_modify(|existing| {
                    if decision_activity_rank(activity) > decision_activity_rank(*existing) {
                        *existing = activity;
                    }
                })
                .or_insert(activity);
        }
        if let Some(triage) = self.triage.as_mut()
            && triage.active.card == card
        {
            triage.active.answering_request_id = None;
            triage.active.answered_request_id = None;
            triage.active.phase = TriagePhase::NeedsRefresh;
        }
    }

    /// Clears any disconnected-pending marker once live state arrives from the
    /// daemon (snapshot, activity, or reconnect) or the conversation resets.
    pub(super) fn clear_disconnected(&mut self, session: TerminalId) {
        self.disconnected_pending.remove(&session);
    }

    /// Updates active triage after a reconnect/rebind on `card` attaches a
    /// live handle so the bar never stays stuck in `NeedsRefresh`.
    pub(super) fn note_reconnected(
        &mut self,
        card: CardId,
        session: TerminalId,
        live_requests: &[crate::chat::Request],
        hydrated: bool,
    ) {
        if let Some(triage) = self.triage.as_mut()
            && triage.active.card == card
        {
            triage.active.session = session;
            triage.active.answering_request_id = None;
            triage.active.answered_request_id = None;
        }
        self.note_requests_observed(session, live_requests, hydrated);
    }

    /// Returns the last decision state seen before disconnect.
    pub(super) fn disconnected_activity(&self, session: TerminalId) -> Option<ActivityState> {
        self.disconnected_pending.get(&session).copied()
    }

    /// Drops disconnected markers whose conversations no longer have any open
    /// current-host pane.
    pub(super) fn prune_open(&mut self, open_sessions: &HashSet<TerminalId>) {
        self.disconnected_pending
            .retain(|session, _| open_sessions.contains(session));
    }

    pub(super) fn note_answer_sent(&mut self, session: TerminalId, request_id: &str) {
        if let Some(triage) = self.triage.as_mut()
            && triage.active.session == session
        {
            triage.active.answering_request_id = Some(request_id.to_owned());
        }
    }

    pub(super) fn note_answer_finished(
        &mut self,
        session: TerminalId,
        request_id: &str,
        ok: bool,
        live_requests: &[crate::chat::Request],
        hydrated: bool,
    ) {
        let Some(triage) = self.triage.as_mut() else {
            return;
        };
        if triage.active.session != session {
            return;
        }
        if triage.active.answering_request_id.as_deref() == Some(request_id) {
            triage.active.answering_request_id = None;
        }
        if ok {
            let remaining: Vec<String> = live_requests
                .iter()
                .map(|req| req.id.clone())
                .filter(|id| id != request_id)
                .collect();
            triage.active.answered_request_id = live_requests
                .iter()
                .any(|req| req.id == request_id)
                .then(|| request_id.to_owned());
            triage.active.seen_request_ids = remaining.clone();
            if remaining.is_empty() {
                triage.active.phase = TriagePhase::Answered;
            } else {
                triage.active.phase = TriagePhase::Reviewing;
            }
        } else {
            self.note_requests_observed(session, live_requests, hydrated);
        }
    }

    pub(super) fn note_requests_observed(
        &mut self,
        session: TerminalId,
        live_requests: &[crate::chat::Request],
        hydrated: bool,
    ) {
        let Some(triage) = self.triage.as_mut() else {
            return;
        };
        if triage.active.session != session {
            return;
        }
        if !hydrated {
            return;
        }
        let next_ids: Vec<String> = live_requests.iter().map(|req| req.id.clone()).collect();
        // Once the daemon's snapshot drops the just-answered request ID, clear
        // the transient ack suppression marker.
        if let Some(answered) = triage.active.answered_request_id.as_deref()
            && !next_ids.iter().any(|id| id == answered)
        {
            triage.active.answered_request_id = None;
        }
        let effective_ids: Vec<String> = next_ids
            .iter()
            .filter(|id| Some(id.as_str()) != triage.active.answered_request_id.as_deref())
            .cloned()
            .collect();
        match triage.active.phase {
            TriagePhase::Reviewing => {
                if !effective_ids.is_empty() {
                    triage.active.seen_request_ids = effective_ids;
                } else if triage.active.answering_request_id.is_none() {
                    // Hydrated live snapshot is empty: whether the request was
                    // already seen or retired before initial hydration finished,
                    // another window or phone settled it.
                    triage.active.seen_request_ids.clear();
                    triage.active.phase = TriagePhase::AnsweredElsewhere;
                }
            }
            TriagePhase::NeedsRefresh => {
                if !effective_ids.is_empty() {
                    triage.active.seen_request_ids = effective_ids;
                    triage.active.phase = TriagePhase::Reviewing;
                } else {
                    triage.active.seen_request_ids.clear();
                    triage.active.phase = TriagePhase::AnsweredElsewhere;
                }
            }
            TriagePhase::Answered | TriagePhase::AnsweredElsewhere => {
                let has_new_request = effective_ids
                    .iter()
                    .any(|id| !triage.active.seen_request_ids.contains(id));
                triage.active.seen_request_ids = effective_ids;
                if has_new_request {
                    triage.active.phase = TriagePhase::Reviewing;
                }
            }
        }
    }
}

/// Whether a conversation's pending decision is live and answerable or its
/// daemon connection dropped and state needs refreshing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DecisionStatus {
    Pending,
    NeedsRefresh,
}

/// One distinct native chat conversation on the current host awaiting a
/// structured decision (approval, plan review, question, or consent).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DecisionEntry {
    pub session: TerminalId,
    /// Representative open card to focus for this conversation.
    pub card: CardId,
    /// All open current-host cards mirroring this conversation in workspace order.
    pub cards: Vec<CardId>,
    /// Highest-priority waiting state for this conversation.
    #[cfg(test)]
    pub activity: ActivityState,
    /// Number of hydrated live requests currently known on the snapshot (`0`
    /// when only a hidden chat's live `Wake::Activity` has been observed).
    #[cfg(test)]
    pub request_count: usize,
    pub status: DecisionStatus,
}

/// Distinct current-host conversations awaiting the user and those that
/// failed, each ordered in Attention/workspace display order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct DecisionQueue {
    pub entries: Vec<DecisionEntry>,
    /// Panes of the other agents waiting for the user: ones in a terminal,
    /// chats whose agent asked to schedule work, and chats out of sight that
    /// say only that they wait, as one with a form to fill in does. They are
    /// answered in their own way, so no triage follows them.
    pub asking: Vec<CardId>,
    /// A pane of each conversation whose last run went wrong and was not
    /// dealt with since.
    pub failed: Vec<CardId>,
}

/// Every agent to look at. It is read for a press of the shortcuts and for
/// an open palette, and not kept: what is unread changes with every answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ToLookAt {
    queue: DecisionQueue,
    /// A pane of each conversation at rest that has something unread and is
    /// not in `queue`.
    unread: Vec<CardId>,
}

/// Why an agent is one to look at, the most pressing first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Need {
    Waiting,
    /// It waited when its connection dropped.
    Refresh,
    Failed,
    Unread,
}

/// Which way to go through the agents to look at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    Next,
    Previous,
}

/// One agent to look at. Stops sort by what they need, then as the sidebar
/// shows them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stop<'a> {
    need: Need,
    /// Where the first of its panes is in the sidebar's order.
    place: usize,
    step: Step<'a>,
}

impl Stop<'_> {
    fn key(&self) -> (Need, usize) {
        (self.need, self.place)
    }

    fn shows(&self, card: CardId) -> bool {
        self.step.cards().contains(&card)
    }
}

/// The stop after or before `from` in `stops`, which are in order, going
/// around past either end. From nowhere, the way starts at that end.
fn stop_beside<'a>(stops: &[Stop<'a>], from: Option<(Need, usize)>, way: Way) -> Option<Stop<'a>> {
    match way {
        Way::Next => stops
            .iter()
            .find(|stop| Some(stop.key()) > from)
            .or(stops.first()),
        Way::Previous => stops
            .iter()
            .rfind(|stop| from.is_some_and(|from| stop.key() < from))
            .or(stops.last()),
    }
    .copied()
}

impl ToLookAt {
    /// How many agents there are to look at.
    pub(super) fn stop_count(&self) -> usize {
        self.steps().count()
    }

    /// Each agent to look at once, for the most pressing of what it needs.
    fn steps(&self) -> impl Iterator<Item = (Need, Step<'_>)> {
        let waits = |card: &CardId| {
            self.queue.asking.contains(card)
                || self
                    .queue
                    .entries
                    .iter()
                    .any(|entry| entry.cards.contains(card))
        };
        let chats = self.queue.entries.iter().map(|entry| {
            let need = match entry.status {
                DecisionStatus::Pending => Need::Waiting,
                DecisionStatus::NeedsRefresh => Need::Refresh,
            };
            (need, Step::Chat(entry))
        });
        let agents = |need| move |card| (need, Step::Agent(card));
        chats
            .chain(self.queue.asking.iter().map(agents(Need::Waiting)))
            .chain(
                self.queue
                    .failed
                    .iter()
                    .filter(move |card| !waits(card))
                    .map(agents(Need::Failed)),
            )
            .chain(self.unread.iter().map(agents(Need::Unread)))
    }

    /// Every agent to look at, across all workspaces: those waiting for the
    /// user, those that failed, then those with something unread, each in
    /// `order`, the sidebar's.
    fn stops(&self, order: &[CardId]) -> Vec<Stop<'_>> {
        let mut stops: Vec<_> = self
            .steps()
            .map(|(need, step)| Stop {
                need,
                place: order
                    .iter()
                    .position(|card| step.cards().contains(card))
                    .unwrap_or(usize::MAX),
                step,
            })
            .collect();
        stops.sort_by_key(Stop::key);
        stops
    }
}

impl DecisionQueue {
    /// Count of distinct connected conversations currently awaiting the user.
    pub(super) fn pending_count(&self) -> usize {
        self.asking.len()
            + self
                .entries
                .iter()
                .filter(|entry| entry.status == DecisionStatus::Pending)
                .count()
    }

    /// Count of distinct disconnected conversations whose last known state had
    /// a pending decision and now needs refreshing.
    pub(super) fn needs_refresh_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.status == DecisionStatus::NeedsRefresh)
            .count()
    }

    /// Count of distinct connected conversations awaiting a decision other than
    /// `current_session`.
    pub(super) fn other_pending_count(&self, current_session: TerminalId) -> usize {
        self.asking.len()
            + self
                .entries
                .iter()
                .filter(|entry| {
                    entry.status == DecisionStatus::Pending && entry.session != current_session
                })
                .count()
    }

    /// Count of distinct disconnected conversations needing refresh other than
    /// `current_session`.
    pub(super) fn other_needs_refresh_count(&self, current_session: TerminalId) -> usize {
        self.entries
            .iter()
            .filter(|entry| {
                entry.status == DecisionStatus::NeedsRefresh && entry.session != current_session
            })
            .count()
    }

    /// Looks up the deduplicated entry for `session`.
    #[cfg(test)]
    pub(super) fn entry_for_session(&self, session: TerminalId) -> Option<&DecisionEntry> {
        self.entries.iter().find(|entry| entry.session == session)
    }

    /// Where "Next decision" goes from the pane `focused`: the next agent
    /// waiting in `order`, the sidebar's, whether or not that pane waits
    /// itself, and around again. The only one waiting is its own next, so
    /// its remaining requests stay reachable.
    pub(super) fn next_waiting(
        &self,
        order: &[CardId],
        focused: Option<CardId>,
    ) -> Option<Step<'_>> {
        let chats = self
            .entries
            .iter()
            .filter(|entry| entry.status == DecisionStatus::Pending)
            .map(Step::Chat);
        let agents = self.asking.iter().map(Step::Agent);
        next_in_order(order, focused, chats.chain(agents), Step::cards)
    }

    /// The failed conversation after the pane `focused` in `order`.
    pub(super) fn next_failed(&self, order: &[CardId], focused: Option<CardId>) -> Option<CardId> {
        next_in_order(order, focused, self.failed.iter(), |card| {
            std::slice::from_ref(*card)
        })
        .copied()
    }

    /// The disconnected conversation needing refresh after the pane
    /// `focused` in `order`.
    pub(super) fn next_needs_refresh(
        &self,
        order: &[CardId],
        focused: Option<CardId>,
    ) -> Option<&DecisionEntry> {
        let stale = self
            .entries
            .iter()
            .filter(|entry| entry.status == DecisionStatus::NeedsRefresh);
        next_in_order(order, focused, stale, |entry| &entry.cards)
    }

    pub(super) fn summary(&self) -> crate::sidebar::DecisionSummary {
        crate::sidebar::DecisionSummary {
            pending: self.pending_count(),
            needs_refresh: self.needs_refresh_count(),
            failed: self.failed.len(),
        }
    }
}

/// The step that comes first after the pane `focused` in `order`, going
/// around to the start and ending at `focused` itself. A step stands where
/// the first of its panes does, or at `focused` when that is one of them.
fn next_in_order<T>(
    order: &[CardId],
    focused: Option<CardId>,
    steps: impl Iterator<Item = T>,
    cards: impl Fn(&T) -> &[CardId],
) -> Option<T> {
    let front = focused.and_then(|focused| order.iter().position(|card| *card == focused));
    steps.min_by_key(|step| {
        let cards = cards(step);
        let place = if focused.is_some_and(|focused| cards.contains(&focused)) {
            front
        } else {
            order.iter().position(|card| cards.contains(card))
        };
        (place <= front, place)
    })
}

/// Why an answer submission was refused at submission time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AnswerRejection {
    CardElsewhere,
    MissingRuntime,
    HostMismatch,
    ConversationMismatch,
    Disconnected,
    ReadOnly,
    RequestChanged,
    ActionUnavailable,
    /// The cards moved under the pointer a moment ago.
    Settling,
}

/// Activity states that uniquely identify a structured provider decision even
/// when a hidden chat has not yet hydrated its snapshot body.
pub(super) fn is_structured_decision_state(state: ActivityState) -> bool {
    matches!(
        state,
        ActivityState::Approval | ActivityState::Plan | ActivityState::Question
    )
}

/// The conversation a pane shows, for one that shows a chat or a terminal.
fn conversation(card: &CardState) -> Option<TerminalId> {
    match &card.kind {
        CardKind::Chat(session) => Some(session.id),
        CardKind::Terminal(session) => Some(session.id),
        _ => None,
    }
}

fn decision_activity_rank(state: ActivityState) -> u8 {
    match state {
        ActivityState::Approval => 3,
        ActivityState::Plan => 2,
        ActivityState::Question => 1,
        ActivityState::Waiting => 0,
        _ => 0,
    }
}

fn runtime_is_connected(runtime: &Runtime) -> bool {
    runtime.is_connected_live()
}

/// Live pending decision state captured before clearing `agent_activity` on
/// disconnect: the request on screen, and otherwise whatever the chat said it
/// waits for. A form to fill in says only [`ActivityState::Waiting`].
pub(super) fn pending_activity_before_disconnect(
    runtime: &Runtime,
    card_activity: Option<crate::agent::Activity>,
) -> Option<ActivityState> {
    if runtime.is_visible()
        && let Some(request) = crate::chat::leading_request(runtime.snapshot_requests())
    {
        return Some(request.wait());
    }
    card_activity
        .map(|activity| activity.state)
        .filter(|state| state.waits_on_user())
}

/// Answers "Next decision" while nothing waits, and the way through the
/// agents to look at while there are none.
pub(super) fn none_waiting_notice() -> TransientNotice {
    TransientNotice::success(Raised::Asked, "Nothing is waiting for you")
}

/// Answers the shortcuts while there is no agent to look at.
pub(super) fn none_to_look_at_notice() -> TransientNotice {
    TransientNotice::success(Raised::Asked, "No agent is waiting, failed or unread")
}

/// What the command palette says beside "Next failed chat".
pub(super) fn failed_detail(summary: crate::sidebar::DecisionSummary) -> String {
    match summary.failed {
        0 => "No failed chats".into(),
        1 => "1 chat failed".into(),
        n => format!("{n} chats failed"),
    }
}

/// Where a press of "Next decision", or of the shortcuts, goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step<'a> {
    /// A chat whose question, approval or plan it can answer.
    Chat(&'a DecisionEntry),
    /// Another agent, only opened; see [`DecisionQueue::asking`].
    Agent(&'a CardId),
}

impl Step<'_> {
    fn cards(&self) -> &[CardId] {
        match self {
            Self::Chat(entry) => &entry.cards,
            Self::Agent(card) => std::slice::from_ref(card),
        }
    }
}

impl Cagents {
    /// Every pane in the order the sidebar shows them, whichever rows are
    /// folded or filtered out: a channel's panes in its strip's order at the
    /// channel's row, then each pane outside a channel at its own row or its
    /// checkout's. A pane may come more than once; its first place is the
    /// one that counts. Panes no row leads to come last.
    fn cards_in_sidebar_order(&self) -> Vec<CardId> {
        use crate::sidebar::SelectionRow;
        let mut order = Vec::new();
        for project in &self.sidebar_model.projects {
            for row in crate::sidebar::rows_in_sidebar_order(project, &self.sidebar_state) {
                match row {
                    SelectionRow::Channel(id) => order.extend(
                        self.durable
                            .channels
                            .iter()
                            .filter(|channel| channel.id == id)
                            .flat_map(|channel| &channel.cards),
                    ),
                    SelectionRow::Card(card) => order.push(card),
                    SelectionRow::Project(_) | SelectionRow::Worktree(..) => {}
                }
            }
        }
        order.extend(self.durable.cards.iter().map(|card| card.id));
        order
    }

    /// Collects open current-host chat cards by project, then channel, then
    /// the panes outside channels, with a deterministic fallback to remaining
    /// open cards in `durable.cards` order.
    fn ordered_open_current_host_chat_cards(&self) -> Vec<(CardId, TerminalId)> {
        self.ordered_open_current_host_cards()
            .into_iter()
            .filter_map(|card| match &card.kind {
                CardKind::Chat(session) => Some((card.id, session.id)),
                _ => None,
            })
            .collect()
    }

    /// Every open current-host card, project by project. Which comes next is
    /// decided by [`Self::cards_in_sidebar_order`].
    fn ordered_open_current_host_cards(&self) -> Vec<&CardState> {
        let mut seen_cards: HashSet<CardId> = HashSet::new();
        let mut ordered: Vec<&CardState> = Vec::new();
        let mut push_card = |card_id: CardId| {
            if !seen_cards.insert(card_id) {
                return;
            }
            if self.card_elsewhere(card_id) || self.closes_out_of_sight(card_id) {
                return;
            }
            if let Some(card) = self.card_state(card_id)
                && card.existence.is_open()
            {
                ordered.push(card);
            }
        };

        for project in &self.sidebar_model.projects {
            for channel in &project.channels {
                if let Some(durable_channel) =
                    self.durable.channels.iter().find(|c| c.id == channel.id)
                {
                    for &card_id in &durable_channel.cards {
                        push_card(card_id);
                    }
                }
            }
            for pane in &project.panes {
                push_card(pane.id);
            }
        }
        for card in &self.durable.cards {
            push_card(card.id);
        }
        ordered
    }

    /// Projects all distinct current-host native chat conversations awaiting a
    /// structured decision, preserving Attention/workspace order and
    /// deduplicating mirrored panes by conversation (`TerminalId`).
    pub(super) fn decision_queue(&self) -> DecisionQueue {
        let focused = self.workspace.focused();
        let mut order: Vec<TerminalId> = Vec::new();
        let mut mirrors: HashMap<TerminalId, Vec<CardId>> = HashMap::new();
        let open = self.ordered_open_current_host_cards();

        for card in &open {
            let CardKind::Chat(session) = &card.kind else {
                continue;
            };
            let (card_id, session_id) = (card.id, session.id);
            mirrors
                .entry(session_id)
                .or_insert_with(|| {
                    order.push(session_id);
                    Vec::new()
                })
                .push(card_id);
        }

        let mut entries = Vec::new();
        for session in order {
            let cards = mirrors.remove(&session).unwrap_or_default();
            if let Some(entry) = self.project_decision_entry(session, cards, focused) {
                entries.push(entry);
            }
        }
        // The strip and the marks answer the same question, so whatever a
        // mark says waits for the user has a turn, and so does every failure.
        // Panes of one conversation have one turn between them.
        let mut waiting: HashSet<TerminalId> = entries.iter().map(|entry| entry.session).collect();
        let mut failing: HashSet<TerminalId> = HashSet::new();
        let mut asking = Vec::new();
        let mut failed = Vec::new();
        for card in open {
            let attention = self.sidebar_state.card_attention(card.id);
            // A chat's own question is an entry above, or was answered since
            // the state last read here.
            let answerable = matches!(card.kind, CardKind::Chat(_))
                && self
                    .sidebar_state
                    .card_activity(card.id)
                    .is_some_and(|activity| is_structured_decision_state(activity.state));
            if attention.waits_on_user()
                && !answerable
                && conversation(card).is_none_or(|session| waiting.insert(session))
            {
                asking.push(card.id);
            }
            if attention.failure().is_some()
                && conversation(card).is_none_or(|session| failing.insert(session))
            {
                failed.push(card.id);
            }
        }
        DecisionQueue {
            entries,
            asking,
            failed,
        }
    }

    /// Every agent to look at: those of [`Self::decision_queue`], and those
    /// with something unread.
    pub(super) fn agents_to_look_at(&self) -> ToLookAt {
        let queue = self.decision_queue();
        let mut told: HashSet<TerminalId> = self.waiting_conversations(&queue).collect();
        told.extend(queue.failed.iter().filter_map(|&card| self.shown_in(card)));
        let unread = self
            .ordered_open_current_host_cards()
            .into_iter()
            .filter(|card| {
                let attention = self.sidebar_state.card_attention(card.id);
                // Work in progress has more to say once it ends.
                attention.unread != 0
                    && attention.working == 0
                    && conversation(card).is_none_or(|session| told.insert(session))
            })
            .map(|card| card.id)
            .collect();
        ToLookAt { queue, unread }
    }

    /// The conversations in `queue` that wait for the user, connected or not.
    fn waiting_conversations(&self, queue: &DecisionQueue) -> impl Iterator<Item = TerminalId> {
        let asking = queue.asking.iter().filter_map(|&card| self.shown_in(card));
        queue
            .entries
            .iter()
            .map(|entry| entry.session)
            .chain(asking)
    }

    /// The conversation the pane `card` shows.
    fn shown_in(&self, card: CardId) -> Option<TerminalId> {
        self.card_state(card).and_then(conversation)
    }

    fn project_decision_entry(
        &self,
        session: TerminalId,
        cards: Vec<CardId>,
        focused: Option<CardId>,
    ) -> Option<DecisionEntry> {
        let mut any_connected = false;
        let mut any_hydrated_visible = false;
        let mut latest_hydrated_snapshot: Option<Arc<crate::chat::Snapshot>> = None;
        let mut hidden_activity: Option<ActivityState> = None;
        let mut disconnected_requests: Option<(ActivityState, usize)> = None;

        for &card in &cards {
            let runtime = match self.cards.get(&card) {
                Some(CardRuntime::Chat(runtime)) => Some(runtime.as_ref()),
                _ => None,
            };
            let connected = runtime.is_some_and(runtime_is_connected);
            if connected {
                any_connected = true;
                // Only a visible connected runtime with a resident snapshot
                // actively receives ServerMessage::ChatChanged updates. Hidden
                // runtimes (warm or cold) keep a frozen snapshot while relying
                // on Wake::Activity, so they must never override or ghost-pin
                // live activity.
                if let Some(runtime) = runtime
                    && runtime.is_visible()
                    && let Some((resident, _)) = runtime
                        .handle()
                        .and_then(|handle| handle.resident_snapshot_with_clock())
                {
                    any_hydrated_visible = true;
                    let replace = latest_hydrated_snapshot.as_ref().is_none_or(|existing| {
                        resident.generation > existing.generation
                            || (resident.generation == existing.generation
                                && resident.requests.len() > existing.requests.len())
                    });
                    if replace {
                        latest_hydrated_snapshot = Some(resident);
                    }
                }
                if let Some(activity) = self
                    .sidebar_state
                    .card_activity(card)
                    .map(|entry| entry.state)
                    .filter(|state| is_structured_decision_state(*state))
                {
                    let replace = hidden_activity.is_none_or(|existing| {
                        decision_activity_rank(activity) > decision_activity_rank(existing)
                    });
                    if replace {
                        hidden_activity = Some(activity);
                    }
                }
            } else {
                // Disconnected (either already processed via Wake::Disconnected
                // or transport-dropped just before Wake::Disconnected runs).
                if let Some(runtime) = runtime
                    && runtime.is_visible()
                    && let Some(leading) = crate::chat::leading_request(runtime.snapshot_requests())
                {
                    let activity = leading.wait();
                    let count = runtime.snapshot_requests().len();
                    let replace = disconnected_requests.is_none_or(|(existing, existing_count)| {
                        decision_activity_rank(activity) > decision_activity_rank(existing)
                            || (decision_activity_rank(activity)
                                == decision_activity_rank(existing)
                                && count > existing_count)
                    });
                    if replace {
                        disconnected_requests = Some((activity, count));
                    }
                } else if let Some(activity) = self
                    .sidebar_state
                    .card_activity(card)
                    .map(|entry| entry.state)
                    .filter(|state| state.waits_on_user())
                {
                    let replace = disconnected_requests.is_none_or(|(existing, _)| {
                        decision_activity_rank(activity) > decision_activity_rank(existing)
                    });
                    if replace {
                        disconnected_requests = Some((activity, 0));
                    }
                }
            }
        }

        let (status, _activity, _request_count) = if any_connected {
            if any_hydrated_visible {
                let snapshot = latest_hydrated_snapshot?;
                let leading = crate::chat::leading_request(&snapshot.requests)?;
                (
                    DecisionStatus::Pending,
                    leading.wait(),
                    snapshot.requests.len(),
                )
            } else if let Some(activity) = hidden_activity {
                (DecisionStatus::Pending, activity, 0)
            } else {
                return None;
            }
        } else if let Some((activity, count)) = disconnected_requests {
            (DecisionStatus::NeedsRefresh, activity, count)
        } else if let Some(activity) = self.decision_inbox.disconnected_activity(session) {
            (DecisionStatus::NeedsRefresh, activity, 0)
        } else {
            return None;
        };

        let card = self.representative_decision_card(&cards, focused, any_connected)?;
        Some(DecisionEntry {
            session,
            card,
            cards,
            #[cfg(test)]
            activity: _activity,
            #[cfg(test)]
            request_count: _request_count,
            status,
        })
    }

    fn representative_decision_card(
        &self,
        cards: &[CardId],
        focused: Option<CardId>,
        prefer_connected: bool,
    ) -> Option<CardId> {
        let is_connected = |card: CardId| {
            matches!(
                self.cards.get(&card),
                Some(CardRuntime::Chat(runtime)) if runtime_is_connected(runtime)
            )
        };
        let is_hydrated = |card: CardId| {
            matches!(
                self.cards.get(&card),
                Some(CardRuntime::Chat(runtime)) if runtime.is_hydrated_live()
            )
        };
        if let Some(focused_card) = focused
            && cards.contains(&focused_card)
            && (!prefer_connected || is_connected(focused_card))
        {
            return Some(focused_card);
        }
        if prefer_connected {
            if let Some(&card) = cards.iter().find(|&&card| is_hydrated(card)) {
                return Some(card);
            }
            if let Some(&card) = cards.iter().find(|&&card| is_connected(card)) {
                return Some(card);
            }
        }
        cards.first().copied()
    }

    fn return_target_still_reachable(&self, origin: &ReturnTarget) -> bool {
        let card_open = self
            .card_state(origin.card)
            .is_some_and(|card| card.existence.is_open() && !self.closes_out_of_sight(origin.card));
        if card_open {
            return true;
        }
        if let Some(channel_id) = origin.channel
            && self
                .durable
                .channels
                .iter()
                .any(|channel| channel.id == channel_id)
        {
            return true;
        }
        origin.worktree.is_some()
    }

    fn capture_return_target(&self, destination: &DecisionEntry) -> Option<ReturnTarget> {
        let card = self.workspace.focused()?;
        if destination.cards.contains(&card) {
            return None;
        }
        let state = self
            .card_state(card)
            .filter(|state| state.existence.is_open() && !self.closes_out_of_sight(card))?;
        let title = self.card_display_title(state).to_owned();
        let channel = channels_holding(&self.durable.channels, card)
            .next()
            .map(|channel| channel.id);
        let worktree = if channel.is_none() {
            self.unchanneled_card_worktree(state).map(Path::to_path_buf)
        } else {
            None
        };
        Some(ReturnTarget {
            card,
            title,
            channel,
            worktree,
        })
    }

    /// Synchronizes cached decision queue, sidebar decision counts, and active
    /// triage validity (clearing triage when the triaged card closes or the
    /// user manually navigates to another pane).
    pub(super) fn sync_decision_inbox_summary(&mut self) {
        let open_sessions: HashSet<TerminalId> = self
            .ordered_open_current_host_chat_cards()
            .into_iter()
            .map(|(_, session)| session)
            .collect();
        self.decision_inbox.prune_open(&open_sessions);

        let focused = self.workspace.focused();
        if let Some(triage) = self.decision_inbox.triage.as_ref() {
            let active_open = self.card_state(triage.active.card).is_some_and(|card| {
                card.existence.is_open()
                    && !self.card_elsewhere(triage.active.card)
                    && !self.closes_out_of_sight(triage.active.card)
            });
            let navigated_away = focused != Some(triage.active.card);
            if !active_open || navigated_away {
                self.decision_inbox.triage = None;
            }
        }
        let clear_origin = self
            .decision_inbox
            .triage
            .as_ref()
            .and_then(|triage| triage.origin.as_ref())
            .is_some_and(|origin| !self.return_target_still_reachable(origin));
        if clear_origin && let Some(triage) = self.decision_inbox.triage.as_mut() {
            triage.origin = None;
        }

        let queue = self.decision_queue();
        self.sidebar_state.set_decisions(queue.summary());
        // One that goes on and then asks again is one to stop at again.
        if let Some(mut pass) = self.decision_inbox.pass.take() {
            let waiting: HashSet<_> = self.waiting_conversations(&queue).collect();
            pass.seen.retain(|session| waiting.contains(session));
            self.decision_inbox.pass = Some(pass);
        }
        self.decision_inbox.cached_queue = queue;
    }

    /// [`Self::sync_decision_inbox_summary`] after chat `card` published
    /// something, unless that leaves everything it would project as it is.
    /// Working agents publish many times a second, and the full projection
    /// walks every open chat of the window.
    pub(super) fn sync_decision_inbox_for(&mut self, card: CardId, session: TerminalId) {
        if self.decision_inbox_outdated_by(card, session) {
            self.sync_decision_inbox_summary();
        }
        let mut uncounted = std::mem::take(&mut self.decision_inbox.uncounted);
        uncounted.insert(card);
        uncounted.retain(|card| {
            self.card_says_it_waits(*card)
                && !self
                    .decision_inbox
                    .cached_queue
                    .entries
                    .iter()
                    .any(|entry| entry.cards.contains(card))
        });
        self.decision_inbox.uncounted = uncounted;
    }

    /// Whether the cached queue may be out of date now that chat `card`
    /// published something: the conversation is in it, or has something to put
    /// there, or an entry is no longer what it was, or a conversation that
    /// waits has yet to be counted. Triage follows more than the queue, so it
    /// is always brought up to date.
    fn decision_inbox_outdated_by(&self, card: CardId, session: TerminalId) -> bool {
        let focused = self.workspace.focused();
        self.decision_inbox.triage.is_some()
            || !self.decision_inbox.uncounted.is_empty()
            || self.card_awaits_decision(card)
            || self.card_counts_otherwise(card, session)
            || self
                .decision_inbox
                .cached_queue
                .entries
                .iter()
                .any(|entry| {
                    entry.session == session
                        || entry.cards.contains(&card)
                        || self
                            .project_decision_entry(entry.session, entry.cards.clone(), focused)
                            .as_ref()
                            != Some(entry)
                })
    }

    /// Whether chat `card` now waits for the user, or has failed, where the
    /// cached queue says it doesn't, or the other way round. These count by
    /// the chat's mark alone; see [`DecisionQueue::asking`].
    fn card_counts_otherwise(&self, card: CardId, session: TerminalId) -> bool {
        let listed = |cards: &[CardId]| {
            cards.iter().any(|listed| {
                *listed == card
                    || self.card_state(*listed).is_some_and(
                        |listed| matches!(&listed.kind, CardKind::Chat(chat) if chat.id == session),
                    )
            })
        };
        let attention = self.sidebar_state.card_attention(card);
        let queue = &self.decision_inbox.cached_queue;
        (attention.waits_on_user() && !self.card_says_it_waits(card)) != listed(&queue.asking)
            || attention.failure().is_some() != listed(&queue.failed)
    }

    /// Whether the activity `card` last reported is a decision to make. It is
    /// all a chat out of sight counts by: the requests it still holds may have
    /// been answered since.
    fn card_says_it_waits(&self, card: CardId) -> bool {
        self.sidebar_state
            .card_activity(card)
            .is_some_and(|entry| is_structured_decision_state(entry.state))
    }

    /// Whether `card` itself holds something [`Self::project_decision_entry`]
    /// can count as a decision.
    fn card_awaits_decision(&self, card: CardId) -> bool {
        self.card_says_it_waits(card)
            || matches!(
                self.cards.get(&card),
                Some(CardRuntime::Chat(runtime))
                    if !runtime.snapshot_requests().is_empty()
                        || runtime
                            .handle()
                            .and_then(|handle| handle.resident_snapshot_with_clock())
                            .is_some_and(|(resident, _)| !resident.requests.is_empty())
            )
    }

    fn can_navigate_for_decision(&self) -> bool {
        self.window_exit.exit.is_none()
            && !self.workspace_inputs_blocked()
            && !self.focused_repository_is_saving()
            && !self.window_exit.update_prepared
    }

    /// Opens the next distinct current-host conversation awaiting a decision
    /// in the sidebar's order (or cycles through disconnected decisions needing
    /// refresh when no connected decision is waiting), or says that nothing
    /// waits and stays where the user is. Preserves the original
    /// return target across consecutive hops and starts no unrelated providers.
    pub(super) fn open_next_decision(&mut self) -> Task<Message> {
        if !self.can_navigate_for_decision() {
            return Task::none();
        }
        let queue = self.decision_queue();
        let order = self.cards_in_sidebar_order();
        let focused = self.workspace.focused();
        let entry = match queue.next_waiting(&order, focused) {
            Some(Step::Agent(&card)) => {
                let focus = self.focus_attention_card(card);
                self.sync_decision_inbox_summary();
                return focus;
            }
            Some(Step::Chat(entry)) => Some(entry),
            None => queue.next_needs_refresh(&order, focused),
        };
        let Some(entry) = entry.cloned() else {
            self.sidebar_state.set_decisions(queue.summary());
            self.decision_inbox.cached_queue = queue;
            self.status = Some(none_waiting_notice());
            return Task::none();
        };
        self.open_decision(entry)
    }

    /// Goes to the next agent to look at, or the one before, in any
    /// workspace: those waiting for the user first, then those that failed,
    /// then those with something unread. The way on turns aside to an agent
    /// that waits and was not come by yet, and goes on from where it was
    /// after it. Says so when there is none to look at.
    fn open_agent_beside(&mut self, way: Way) -> Task<Message> {
        if !self.can_navigate_for_decision() {
            return Task::none();
        }
        let to_look_at = self.agents_to_look_at();
        let order = self.cards_in_sidebar_order();
        let stops = to_look_at.stops(&order);
        let focused = self.workspace.focused();
        let here = focused.and_then(|card| stops.iter().find(|stop| stop.shows(card)));
        // Going elsewhere takes the focus along, which ends a walk.
        let pass = self.decision_inbox.pass.take();
        let (from, was_aside, mut seen) = match pass.filter(|pass| Some(pass.card) == focused) {
            Some(pass) => {
                let (need, card) = pass.place;
                let place = order.iter().position(|other| *other == card);
                (place.map(|place| (need, place)), pass.aside, pass.seen)
            }
            None => (here.map(Stop::key), false, HashSet::new()),
        };
        let conversation_at = |stop: &Stop<'_>| match stop.step {
            Step::Chat(entry) => Some(entry.session),
            Step::Agent(&card) => self.shown_in(card),
        };
        seen.extend(
            here.filter(|stop| stop.need == Need::Waiting)
                .and_then(conversation_at),
        );
        let beside = if was_aside {
            // The agent turned aside to is not on the way, and the way back
            // from it is to where the walk was.
            let mut others = stops.clone();
            others.retain(|stop| focused.is_none_or(|card| !stop.shows(card)));
            let back = usize::from(way == Way::Previous);
            let from = from.map(|(need, place)| (need, place + back));
            stop_beside(&others, from, way).or(here.copied())
        } else {
            stop_beside(&stops, from, way)
        };
        let Some(beside) = beside else {
            self.status = Some(none_to_look_at_notice());
            return Task::none();
        };
        let mut aside = None;
        if way == Way::Next
            && let Some(from) = from
        {
            let onward = beside.key() > from;
            if !(onward && beside.need == Need::Waiting) {
                aside = stops.iter().copied().find(|stop| {
                    stop.need == Need::Waiting
                        && conversation_at(stop).is_some_and(|session| !seen.contains(&session))
                });
            }
            if !onward && aside.is_none() {
                // Around again, past each of them once more.
                seen.clear();
            }
        }
        let stop = aside.unwrap_or(beside);
        let (need, place) = from.filter(|_| aside.is_some()).unwrap_or(stop.key());
        if stop.need == Need::Waiting {
            seen.extend(conversation_at(&stop));
        }
        let aside = aside.is_some();
        let (card, task) = match stop.step {
            Step::Chat(entry) => {
                let entry = entry.clone();
                (entry.card, self.open_decision(entry))
            }
            Step::Agent(&card) => {
                let focus = self.focus_attention_card(card);
                let read = if self.workspace.focused() == Some(card) {
                    // Its other panes show the same news.
                    let mirrors = self.unread_mirrors(card);
                    self.mark_cards_read(mirrors)
                } else {
                    Task::none()
                };
                self.sync_decision_inbox_summary();
                (card, Task::batch([focus, read]))
            }
        };
        if self.workspace.focused() == Some(card) {
            self.decision_inbox.pass = Some(Pass {
                card,
                place: (need, order.get(place).copied().unwrap_or(card)),
                aside,
                seen,
            });
        }
        task
    }

    /// The other open panes of `card`'s conversation with something unread.
    fn unread_mirrors(&self, card: CardId) -> Vec<CardId> {
        let Some(shown) = self.shown_in(card) else {
            return Vec::new();
        };
        self.durable
            .cards
            .iter()
            .filter(|other| {
                other.id != card
                    && other.existence.is_open()
                    && conversation(other) == Some(shown)
                    && self.sidebar_state.has_card_update(other.id)
            })
            .map(|other| other.id)
            .collect()
    }

    /// Opens `entry` with the bar that leads through decisions and back to
    /// where the user was.
    fn open_decision(&mut self, entry: DecisionEntry) -> Task<Message> {
        let existing_origin = self
            .decision_inbox
            .triage
            .as_ref()
            .filter(|triage| self.workspace.focused() == Some(triage.active.card))
            .and_then(|triage| triage.origin.clone())
            .filter(|origin| {
                !entry.cards.contains(&origin.card) && self.return_target_still_reachable(origin)
            });
        let origin = existing_origin.or_else(|| self.capture_return_target(&entry));

        let seen_request_ids = match self.cards.get(&entry.card) {
            Some(CardRuntime::Chat(runtime)) if runtime.is_hydrated_live() => runtime
                .handle()
                .and_then(|handle| handle.resident_snapshot_with_clock())
                .map(|(snap, _)| snap.requests.iter().map(|r| r.id.clone()).collect())
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let phase = match entry.status {
            DecisionStatus::Pending => TriagePhase::Reviewing,
            DecisionStatus::NeedsRefresh => TriagePhase::NeedsRefresh,
        };
        let focus = self.focus_attention_card(entry.card);
        if self.workspace.focused() == Some(entry.card) {
            self.decision_inbox.triage = Some(TriageState {
                origin,
                active: ActiveDecision {
                    session: entry.session,
                    card: entry.card,
                    seen_request_ids,
                    answering_request_id: None,
                    answered_request_id: None,
                    phase,
                },
            });
        }
        self.sync_decision_inbox_summary();
        focus
    }

    /// Opens the next conversation whose last run went wrong, in the sidebar's
    /// order, going around past the one in view. Opening it leaves its mark.
    pub(super) fn open_next_failed(&mut self) -> Task<Message> {
        if !self.can_navigate_for_decision() {
            return Task::none();
        }
        let queue = self.decision_queue();
        let next = queue.next_failed(&self.cards_in_sidebar_order(), self.workspace.focused());
        self.sidebar_state.set_decisions(queue.summary());
        self.decision_inbox.cached_queue = queue;
        next.map_or_else(Task::none, |card| self.focus_attention_card(card))
    }

    /// Returns to the pane (or its channel/worktree if the pane closed) the
    /// person was in before entering decision triage.
    pub(super) fn return_to_decision_origin(&mut self) -> Task<Message> {
        if !self.can_navigate_for_decision() {
            return Task::none();
        }
        let Some(origin) = self
            .decision_inbox
            .triage
            .take()
            .and_then(|triage| triage.origin)
        else {
            return Task::none();
        };
        if self
            .card_state(origin.card)
            .is_some_and(|card| card.existence.is_open() && !self.closes_out_of_sight(origin.card))
        {
            return self.focus_attention_card(origin.card);
        }
        if let Some(channel) = origin.channel
            && self.durable.channels.iter().any(|c| c.id == channel)
        {
            return self.navigate_to_channel(channel);
        }
        if let Some(worktree) = origin.worktree {
            return self.navigate_to_worktree(worktree, false);
        }
        Task::none()
    }

    /// Handles the triage bar's actions and the shortcuts'.
    pub(super) fn update_decision_inbox(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Next => self.open_next_decision(),
            Action::Go(way) => self.open_agent_beside(way),
            Action::Return => self.return_to_decision_origin(),
            Action::Dismiss => {
                self.decision_inbox.triage = None;
                Task::none()
            }
            Action::Refresh(target) => self.handle_chat_ui(chat_ui::Action::Reconnect(target)),
        }
    }

    /// Renders the compact inline triage bar at the top of the triaged chat
    /// pane, reading the cached decision queue in O(1), wrapping cleanly on
    /// narrow panes, and gating controls when a modal is open.
    pub(super) fn decision_triage_bar(
        &self,
        card: CardId,
        runtime: &Runtime,
        trailing_clearance: f32,
    ) -> Option<Element<'_, Message>> {
        let triage = self.decision_inbox.triage.as_ref()?;
        if triage.active.card != card {
            return None;
        }
        let queue = &self.decision_inbox.cached_queue;
        let other_pending = queue.other_pending_count(triage.active.session);
        let other_needs_refresh = queue.other_needs_refresh_count(triage.active.session);
        let remaining_here = runtime
            .snapshot_requests()
            .iter()
            .filter(|req| Some(req.id.as_str()) != triage.active.answered_request_id.as_deref())
            .count();
        let effective_phase = if !runtime_is_connected(runtime) {
            TriagePhase::NeedsRefresh
        } else {
            triage.active.phase
        };

        let status = match effective_phase {
            TriagePhase::Reviewing => {
                if remaining_here == 0 {
                    "Loading pending decision…".to_owned()
                } else if remaining_here > 1 {
                    format!("Decision · {remaining_here} requests in this chat")
                } else if other_pending > 0 {
                    format!("Decision · {} chats awaiting a decision", other_pending + 1)
                } else {
                    "Decision · 1 chat awaiting a decision".to_owned()
                }
            }
            TriagePhase::Answered => {
                if remaining_here == 1 {
                    "Decision answered · 1 more request here".to_owned()
                } else if remaining_here > 1 {
                    format!("Decision answered · {remaining_here} more requests here")
                } else {
                    "Decision answered".to_owned()
                }
            }
            TriagePhase::AnsweredElsewhere => "Answered elsewhere".to_owned(),
            TriagePhase::NeedsRefresh => "Connection lost — state needs refreshing".to_owned(),
        };

        let interactive = !self.workspace_inputs_blocked();
        let settled = matches!(
            effective_phase,
            TriagePhase::Answered | TriagePhase::AnsweredElsewhere
        ) && remaining_here == 0;
        let mut controls: Vec<Element<'_, Message>> = Vec::with_capacity(4);

        if effective_phase == TriagePhase::NeedsRefresh {
            controls.push(
                crate::ui_controls::button::primary("Refresh")
                    .on_press_maybe(
                        interactive
                            .then_some(Message::DecisionInbox(Action::Refresh(runtime.target))),
                    )
                    .into(),
            );
        }
        if other_pending > 0 {
            let label = format!("Next decision ({other_pending})");
            let button = if settled {
                crate::ui_controls::button::primary(label)
            } else {
                crate::ui_controls::button::secondary(label)
            };
            controls.push(
                button
                    .on_press_maybe(interactive.then_some(Message::DecisionInbox(Action::Next)))
                    .into(),
            );
        } else if other_needs_refresh > 0 {
            let label = format!("Next refresh ({other_needs_refresh})");
            controls.push(
                crate::ui_controls::button::secondary(label)
                    .on_press_maybe(interactive.then_some(Message::DecisionInbox(Action::Next)))
                    .into(),
            );
        }
        if let Some(origin) = triage.origin.as_ref() {
            let title = crate::app::chat_ui::Runtime::short_description(&origin.title, 20);
            let label = format!("Return to {title}");
            let button = if settled && other_pending == 0 {
                crate::ui_controls::button::primary(label)
            } else {
                crate::ui_controls::button::secondary(label)
            };
            controls.push(
                button
                    .on_press_maybe(interactive.then_some(Message::DecisionInbox(Action::Return)))
                    .into(),
            );
        }
        controls.push(
            crate::ui_controls::button::secondary("Done")
                .on_press_maybe(interactive.then_some(Message::DecisionInbox(Action::Dismiss)))
                .into(),
        );

        let right_pad = design::space::M.max(trailing_clearance);
        Some(
            widget::container(
                widget::column::with_children(vec![
                    design::caption(status)
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .into(),
                    widget::flex_row(controls)
                        .spacing(design::space::XS as u16)
                        .into(),
                ])
                .spacing(design::space::XXS)
                .width(Length::Fill),
            )
            .class(design::surface(
                Some(design::raised),
                [design::RADIUS_S; 4],
                true,
            ))
            .padding(
                iced::Padding::new(design::space::XS)
                    .left(design::space::M)
                    .right(right_pad),
            )
            .width(Length::Fill)
            .into(),
        )
    }

    /// Revalidates host, conversation, runtime, exact request, available
    /// action, and that its card stood still, immediately before sending
    /// `Command::Answer`. If the live snapshot already retired or replaced the
    /// request (for example answered on another window or phone before
    /// `Wake::Changed` ran), refreshes the runtime immediately and refuses
    /// submission.
    pub(super) fn validate_answer_submission(
        &mut self,
        submission: &AnswerSubmission,
    ) -> Result<(), AnswerRejection> {
        let target = submission.target;
        if self.card_elsewhere(target.card) {
            return Err(AnswerRejection::CardElsewhere);
        }
        if self.chat_start_pending(target.card)
            || self.chat_closed_elsewhere(target.card)
            || self.closes_out_of_sight(target.card)
        {
            return Err(AnswerRejection::MissingRuntime);
        }
        let open_session = self.card_state(target.card).and_then(|card| {
            if !card.existence.is_open() {
                return None;
            }
            match &card.kind {
                CardKind::Chat(session) => Some(session.id),
                _ => None,
            }
        });
        if open_session != Some(submission.session) {
            return Err(AnswerRejection::ConversationMismatch);
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Err(AnswerRejection::MissingRuntime);
        };
        if runtime.session.id != submission.session {
            return Err(AnswerRejection::ConversationMismatch);
        }
        if runtime.is_read_only_or_stopped() {
            return Err(AnswerRejection::ReadOnly);
        }
        let Some(handle) = runtime.handle().cloned() else {
            self.sync_decision_inbox_summary();
            return Err(AnswerRejection::Disconnected);
        };
        if !runtime.is_connected_live() {
            self.sync_decision_inbox_summary();
            return Err(AnswerRejection::Disconnected);
        }
        let Some(live_proof) = handle.proof().filter(|proof| proof.is_complete()) else {
            return Err(AnswerRejection::HostMismatch);
        };
        if submission.host.as_ref() != Some(&live_proof) {
            return Err(AnswerRejection::HostMismatch);
        }
        let live = handle.snapshot();
        if live.exited || live.read_only_reason.is_some() {
            return Err(AnswerRejection::ReadOnly);
        }
        if !live.requests.contains(&submission.request) {
            // Another window, phone, or replacement prompt moved the daemon
            // ahead of the UI frame: pull the new state into the runtime now
            // so the retired request leaves the screen immediately.
            runtime.refresh();
            let provider = runtime.session.launch.provider;
            let hydrated = runtime.is_hydrated_live();
            let updated_requests = runtime.snapshot_requests().to_vec();
            let (state, background) = (live.activity(), live.background());
            self.observe_agent_status_for_card(
                target.card,
                Some(crate::agent::Activity::new(provider, state)),
                background,
            );
            self.decision_inbox.note_requests_observed(
                submission.session,
                &updated_requests,
                hydrated,
            );
            self.sync_decision_inbox_summary();
            return Err(AnswerRejection::RequestChanged);
        }
        if !runtime.snapshot_requests().contains(&submission.request) {
            return Err(AnswerRejection::RequestChanged);
        }
        if !submission
            .request
            .actions
            .iter()
            .any(|choice| choice.id == submission.action)
        {
            return Err(AnswerRejection::ActionUnavailable);
        }
        if runtime.requests_settling() {
            return Err(AnswerRejection::Settling);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Provider;
    use crate::app::chat_ui::{Action as ChatAction, AnswerSubmission, Target};
    use crate::chat::client::ClientHandle;
    use crate::chat::{Choice, Field, Item, ItemContent, Phase, Request, RequestKind, Snapshot};
    use crate::model::{BootId, CardKind, HostIncarnation, HostSessionId};

    /// The chat "Next decision" opens from the pane `focused`.
    fn next_chat(app: &Cagents, focused: Option<CardId>) -> Option<TerminalId> {
        let queue = app.decision_queue();
        match queue.next_waiting(&app.cards_in_sidebar_order(), focused)? {
            Step::Chat(entry) => Some(entry.session),
            Step::Agent(_) => None,
        }
    }

    fn sample_request(kind: RequestKind, id: &str, title: &str, description: &str) -> Request {
        let actions = match kind {
            RequestKind::Approval => vec![
                Choice {
                    id: crate::chat::DENY.into(),
                    label: "Deny".into(),
                    description: String::new(),
                },
                Choice {
                    id: "allow".into(),
                    label: "Allow once".into(),
                    description: String::new(),
                },
            ],
            RequestKind::Plan => vec![
                Choice {
                    id: "keep_planning".into(),
                    label: "Keep planning".into(),
                    description: String::new(),
                },
                Choice {
                    id: "approve".into(),
                    label: "Approve plan".into(),
                    description: String::new(),
                },
            ],
            RequestKind::Question => vec![Choice {
                id: "submit".into(),
                label: "Send answer".into(),
                description: String::new(),
            }],
            RequestKind::Consent => vec![
                Choice {
                    id: "decline".into(),
                    label: "Decline".into(),
                    description: String::new(),
                },
                Choice {
                    id: "accept".into(),
                    label: "Accept".into(),
                    description: String::new(),
                },
            ],
        };
        Request {
            kind,
            id: id.into(),
            title: title.into(),
            description: description.into(),
            fields: if kind == RequestKind::Question {
                vec![Field {
                    id: "answer".into(),
                    label: "Choice".into(),
                    description: String::new(),
                    choices: vec![
                        Choice {
                            id: "a".into(),
                            label: "A".into(),
                            description: String::new(),
                        },
                        Choice {
                            id: "b".into(),
                            label: "B".into(),
                            description: String::new(),
                        },
                    ],
                    multiple: false,
                    secret: false,
                    initial: String::new(),
                    choices_only: false,
                }]
            } else {
                Vec::new()
            },
            actions,
            subject: None,
        }
    }

    fn show_chat(app: &mut Cagents, card: CardId, visible: bool) {
        if let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) {
            runtime.show_for_test(visible);
        }
    }

    fn publish_requests(app: &mut Cagents, card: CardId, requests: Vec<Request>) {
        let runtime = match app.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime,
            _ => panic!("expected live chat runtime"),
        };
        let target = runtime.target;
        let handle = runtime.handle().cloned().expect("live handle");
        let next_activity = crate::chat::leading_request(&requests)
            .map_or(ActivityState::Idle, crate::chat::Request::wait);
        let mut next = (**runtime.snapshot_for_test()).clone();
        next.ready = true;
        next.generation = next.generation.saturating_add(1);
        next.requests = requests;
        handle.publish_delta_snapshot_for_test(next);
        handle.observe_activity_for_test(next_activity);
        app.chat_runtime_mut(target).unwrap().refresh();
        let (state, background) = handle.take_activity();
        let activity = app.chat_runtime(target).unwrap().observed_activity(state);
        app.observe_agent_status_for_card(card, Some(activity), background);
        let session = app.chat_runtime(target).unwrap().session.id;
        app.sync_decision_inbox_for(card, session);
        assert_eq!(app.decision_queue(), app.decision_inbox.cached_queue);
    }

    /// Has `card` report `state` alone, as [`Wake::Activity`] does.
    ///
    /// [`Wake::Activity`]: crate::chat::client::Wake::Activity
    fn report_activity(app: &mut Cagents, card: CardId, state: ActivityState) {
        let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
            panic!("expected live chat runtime");
        };
        let handle = runtime.handle().cloned().expect("live handle");
        handle.observe_activity_for_test(state);
        let (state, background) = handle.take_activity();
        let activity = runtime.observed_activity(state);
        let session = runtime.session.id;
        app.observe_agent_status_for_card(card, Some(activity), background);
        app.sync_decision_inbox_for(card, session);
    }

    fn add_live_chat(app: &mut Cagents, title: &str) -> (CardId, Target, TerminalId) {
        let card = super::super::chat_ui::tests::live_chat_for_provider(
            app,
            Provider::Claude,
            Some(title),
        );
        if let Some(state) = Arc::make_mut(&mut app.durable)
            .cards
            .iter_mut()
            .find(|c| c.id == card)
        {
            state.title = title.into();
        }
        let runtime = match app.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime,
            _ => panic!("expected live chat runtime"),
        };
        (card, runtime.target, runtime.session.id)
    }

    fn add_mirrored_chat(app: &mut Cagents, source_card: CardId) -> (CardId, Target) {
        let (source_state, source_handle) = {
            let state = app.card_state(source_card).unwrap().clone();
            let runtime = match app.cards.get(&source_card) {
                Some(CardRuntime::Chat(runtime)) => runtime,
                _ => panic!("expected source chat"),
            };
            (state, runtime.handle().cloned().expect("source handle"))
        };
        let mut mirror_state = source_state;
        let mirror_card = CardId::new();
        mirror_state.id = mirror_card;
        let session = match &mirror_state.kind {
            CardKind::Chat(session) => session.clone(),
            _ => unreachable!(),
        };
        Arc::make_mut(&mut app.durable).cards.push(mirror_state);
        let target = Target {
            card: mirror_card,
            generation: 1,
        };
        let mut runtime = Runtime::live_for_test(target, session, source_handle);
        runtime.refresh();
        app.cards
            .insert(mirror_card, CardRuntime::Chat(Box::new(runtime)));
        (mirror_card, target)
    }

    #[test]
    fn twenty_panes_with_mixed_decisions_mirrors_and_terminals_preserve_workspace_order_and_dedup()
    {
        let mut app = super::super::tests::context_inspector_test_app(false);

        for idx in 0..7 {
            let _ = add_live_chat(&mut app, &format!("idle-before-{idx}"));
        }

        let (approval_card, _, approval_session) = add_live_chat(&mut app, "deploy-service");
        let approval_req_1 = sample_request(
            RequestKind::Approval,
            "appr-1",
            "Allow Bash",
            "Run cargo test",
        );
        let approval_req_2 = sample_request(
            RequestKind::Question,
            "appr-2",
            "Pick target",
            "Which lane?",
        );
        publish_requests(
            &mut app,
            approval_card,
            vec![approval_req_1, approval_req_2],
        );

        let _ = add_live_chat(&mut app, "deploy-service");

        let mut term = super::super::tests::terminal_card_state();
        let term_card = term.id;
        term.title = "shell-wait".into();
        Arc::make_mut(&mut app.durable).cards.push(term);
        app.observe_agent_activity_for_card(
            term_card,
            Some(crate::agent::Activity::new(
                Provider::Claude,
                ActivityState::Waiting,
            )),
        );

        let (question_card, _, question_session) = add_live_chat(&mut app, "schema-migration");
        let question_req = sample_request(
            RequestKind::Question,
            "q-1",
            "Choose migration",
            "Drop legacy table?",
        );
        publish_requests(&mut app, question_card, vec![question_req]);

        let (approval_mirror, _) = add_mirrored_chat(&mut app, approval_card);

        let (plan_card, _, plan_session) = add_live_chat(&mut app, "refactor-plan");
        let plan_req = sample_request(
            RequestKind::Plan,
            "plan-1",
            "Review plan",
            "1. Split module\n2. Add tests",
        );
        publish_requests(&mut app, plan_card, vec![plan_req]);

        for idx in 0..7 {
            let _ = add_live_chat(&mut app, &format!("idle-after-{idx}"));
        }

        assert!(app.durable.cards.len() >= 20);
        // Focus and show approval_card so its visible hydrated mirror exposes
        // its full 2-request count.
        drop(app.focus_workspace_card(approval_card));
        show_chat(&mut app, approval_card, true);
        let approval_handle = match app.cards.get(&approval_card) {
            Some(CardRuntime::Chat(runtime)) => runtime.handle().cloned().unwrap(),
            _ => unreachable!(),
        };
        let mut hydrated = match app.cards.get(&approval_card) {
            Some(CardRuntime::Chat(runtime)) => (**runtime.snapshot_for_test()).clone(),
            _ => unreachable!(),
        };
        hydrated.generation = hydrated.generation.saturating_add(1);
        approval_handle.publish_delta_snapshot_for_test(hydrated);
        if let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&approval_card) {
            runtime.refresh();
        }
        app.sync_decision_inbox_summary();
        // The three chats and the terminal that waits among them.
        assert_eq!(app.sidebar_state.decisions().pending, 4);
        assert_eq!(app.sidebar_state.decisions().needs_refresh, 0);

        let queue = app.decision_queue();
        let ordered_sessions: Vec<TerminalId> = queue.entries.iter().map(|e| e.session).collect();
        assert_eq!(
            ordered_sessions,
            vec![approval_session, question_session, plan_session]
        );
        assert_eq!(queue.entries[0].cards, vec![approval_card, approval_mirror]);
        assert_eq!(queue.entries[0].request_count, 2);

        for (focused, next) in [
            (None, approval_session),
            (Some(approval_card), question_session),
            (Some(question_card), plan_session),
            (Some(term_card), approval_session),
        ] {
            assert_eq!(next_chat(&app, focused), Some(next));
        }
        // From a pane that waits for nothing, the next is the one below it,
        // not the first of all. The terminal is last: each new chat opened
        // beside the one before it.
        let idle = |title: &str| {
            app.durable
                .cards
                .iter()
                .find(|card| card.title == title)
                .unwrap()
                .id
        };
        assert_eq!(
            next_chat(&app, Some(idle("idle-before-3"))),
            Some(approval_session)
        );
        for focused in [plan_card, idle("idle-after-0")] {
            assert_eq!(
                queue.next_waiting(&app.cards_in_sidebar_order(), Some(focused)),
                Some(Step::Agent(&term_card))
            );
        }
    }

    /// What a working agent publishes leaves the queue alone, and the request
    /// it stops on, and the answer to that, each reach it.
    #[test]
    fn a_publishing_chat_projects_the_queue_only_while_it_awaits_a_decision() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (waiting, _, waiting_session) = add_live_chat(&mut app, "waiting");
        let (working, _, working_session) = add_live_chat(&mut app, "working");
        show_chat(&mut app, waiting, true);
        show_chat(&mut app, working, true);
        let ask = |id| {
            vec![sample_request(
                RequestKind::Approval,
                id,
                "Run",
                "cargo test",
            )]
        };

        publish_requests(&mut app, waiting, ask("first"));
        publish_requests(&mut app, working, Vec::new());
        assert_eq!(app.sidebar_state.decisions().pending, 1);
        assert!(!app.decision_inbox_outdated_by(working, working_session));
        assert!(app.decision_inbox_outdated_by(waiting, waiting_session));
        publish_requests(&mut app, working, ask("second"));
        assert_eq!(app.sidebar_state.decisions().pending, 2);
        publish_requests(&mut app, working, Vec::new());
        assert_eq!(app.sidebar_state.decisions().pending, 1);

        let sessions: Vec<_> = app
            .decision_inbox
            .cached_queue
            .entries
            .iter()
            .map(|entry| entry.session)
            .collect();
        assert_eq!(sessions, [waiting_session]);

        // Hidden, a chat counts by its activity, which here has not said that
        // it waits; the next wake of any other notices.
        show_chat(&mut app, waiting, false);
        app.observe_agent_activity_for_card(waiting, None);
        assert!(app.decision_inbox_outdated_by(working, working_session));
    }

    /// What is unread is left to the shortcuts and the palette: an answer, and
    /// news in another pane of a chat at work, leave the queue as it is.
    #[test]
    fn unread_news_never_projects_the_queue() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (chat, _, session) = add_live_chat(&mut app, "streaming");
        let (hidden, _) = add_mirrored_chat(&mut app, chat);
        show_chat(&mut app, chat, true);
        publish_requests(&mut app, chat, Vec::new());
        app.sidebar_state.observe_card_update(hidden);
        for state in [ActivityState::Working, ActivityState::Idle] {
            report_activity(&mut app, chat, state);
            assert!(!app.decision_inbox_outdated_by(chat, session), "{state:?}");
        }
        assert_eq!(app.agents_to_look_at().stop_count(), 1);
    }

    /// A chat keeps the request it showed when it left the screen. Once that is
    /// answered elsewhere it holds up nothing, and other chats' wakes stay cheap.
    #[test]
    fn a_hidden_chat_answered_elsewhere_leaves_the_queue_settled() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (asking, _, _) = add_live_chat(&mut app, "asking");
        let (working, _, working_session) = add_live_chat(&mut app, "working");
        show_chat(&mut app, asking, true);
        show_chat(&mut app, working, true);
        publish_requests(&mut app, working, Vec::new());
        let request = sample_request(RequestKind::Approval, "first", "Run", "cargo test");
        publish_requests(&mut app, asking, vec![request]);
        show_chat(&mut app, asking, false);
        assert_eq!(app.sidebar_state.decisions().pending, 1);

        report_activity(&mut app, asking, ActivityState::Working);
        assert_eq!(app.sidebar_state.decisions().pending, 0);
        assert!(
            app.card_awaits_decision(asking),
            "it still holds the request"
        );
        assert!(app.decision_inbox.uncounted.is_empty());
        assert!(!app.decision_inbox_outdated_by(working, working_session));
    }

    /// A chat that waits for something other than a decision, or failed,
    /// counts by its mark, and so does its going on.
    #[test]
    fn a_hidden_chat_that_waits_or_fails_is_counted_until_it_goes_on() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (chat, _, session) = add_live_chat(&mut app, "elsewhere");
        show_chat(&mut app, chat, true);
        publish_requests(&mut app, chat, Vec::new());
        show_chat(&mut app, chat, false);
        let counted = |app: &Cagents| {
            let queue = &app.decision_inbox.cached_queue;
            (queue.asking.len(), queue.failed.len())
        };
        report_activity(&mut app, chat, ActivityState::Waiting);
        assert_eq!(counted(&app), (1, 0));
        report_activity(&mut app, chat, ActivityState::Working);
        assert_eq!(counted(&app), (0, 0));

        // A run that failed counts once it is over, until it is tried again.
        let failed = [(chat, crate::sidebar::Failure::Failed)];
        app.sidebar_state.set_failures(failed.into());
        report_activity(&mut app, chat, ActivityState::Idle);
        assert_eq!(counted(&app), (0, 1));
        report_activity(&mut app, chat, ActivityState::Working);
        assert_eq!(counted(&app), (0, 0));
        assert!(!app.decision_inbox_outdated_by(chat, session));
    }

    /// A form to fill in counts and is reached on screen, out of sight, and
    /// once the chat's connection drops, as an approval is.
    #[test]
    fn a_form_out_of_sight_stays_counted_when_its_chat_disconnects() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (asking, target, session) = add_live_chat(&mut app, "asking");
        let (elsewhere, _, _) = add_live_chat(&mut app, "elsewhere");
        show_chat(&mut app, asking, true);
        let form = sample_request(RequestKind::Consent, "form", "Fill in", "Which region?");
        publish_requests(&mut app, asking, vec![form]);
        assert_eq!(app.sidebar_state.decisions().pending, 1);

        show_chat(&mut app, asking, false);
        report_activity(&mut app, asking, ActivityState::Waiting);
        assert_eq!(app.sidebar_state.decisions().pending, 1);
        assert_eq!(app.agents_to_look_at().stop_count(), 1);
        drop(app.focus_workspace_card(elsewhere));
        drop(app.open_next_decision());
        assert_eq!(app.workspace.focused(), Some(asking));

        drop(app.focus_workspace_card(elsewhere));
        show_chat(&mut app, asking, false);
        let handle = app.chat_runtime(target).unwrap().handle().cloned().unwrap();
        handle.disconnect_for_test();
        let pending = pending_activity_before_disconnect(
            app.chat_runtime(target).unwrap(),
            app.sidebar_state.card_activity(asking),
        );
        assert_eq!(pending, Some(ActivityState::Waiting));
        app.decision_inbox
            .note_disconnected(asking, session, pending);
        app.chat_runtime_mut(target)
            .unwrap()
            .set_disconnected_for_test(true);
        app.observe_agent_activity_for_card(asking, None);
        app.sync_decision_inbox_summary();
        let decisions = app.sidebar_state.decisions();
        assert_eq!((decisions.pending, decisions.needs_refresh), (0, 1));
        assert_eq!(app.agents_to_look_at().stop_count(), 1);
        drop(app.open_next_decision());
        assert_eq!(app.workspace.focused(), Some(asking));
    }

    /// A chat on screen says it waits before its request arrives, and leaves
    /// the screen in between: the next wake of any other chat counts it.
    #[test]
    fn a_chat_hidden_before_its_request_arrives_is_counted_by_the_next_wake() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (asking, _, _) = add_live_chat(&mut app, "asking");
        let (working, _, _) = add_live_chat(&mut app, "working");
        show_chat(&mut app, asking, true);
        show_chat(&mut app, working, true);
        publish_requests(&mut app, asking, Vec::new());

        report_activity(&mut app, asking, ActivityState::Approval);
        assert_eq!(app.sidebar_state.decisions().pending, 0);

        show_chat(&mut app, asking, false);
        publish_requests(&mut app, working, Vec::new());
        assert_eq!(app.sidebar_state.decisions().pending, 1);
        assert!(app.decision_inbox.uncounted.is_empty());
    }

    #[test]
    fn warm_hidden_chats_project_live_activity_without_false_negatives_or_ghost_decisions() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (chat_a, target_a, session_a) = add_live_chat(&mut app, "warm-hidden-a");
        let (chat_b, _, _) = add_live_chat(&mut app, "other-pane");

        // chat_a is warm (resident snapshot empty) and hidden (not visible).
        // Agent asks for approval via Wake::Activity -> must appear as Pending!
        drop(app.focus_workspace_card(chat_b));
        assert!(!app.chat_runtime(target_a).unwrap().is_visible());
        app.observe_agent_activity_for_card(
            chat_a,
            Some(crate::agent::Activity::new(
                Provider::Claude,
                ActivityState::Approval,
            )),
        );
        app.sync_decision_inbox_summary();
        assert_eq!(app.decision_queue().pending_count(), 1);
        assert_eq!(app.decision_queue().entries[0].session, session_a);

        // Now chat_a had a hydrated request when visible, then hides (frozen
        // snapshot still holds [req-1]), and phone answers it so Wake::Activity
        // reports Idle -> must NOT remain a ghost Pending decision!
        drop(app.focus_workspace_card(chat_a));
        show_chat(&mut app, chat_a, true);
        publish_requests(
            &mut app,
            chat_a,
            vec![sample_request(
                RequestKind::Approval,
                "req-ghost",
                "Allow",
                "ls",
            )],
        );
        drop(app.focus_workspace_card(chat_b));
        show_chat(&mut app, chat_a, false);
        assert!(!app.chat_runtime(target_a).unwrap().is_visible());
        // Snapshot on chat_a still has req-ghost, but live Wake::Activity says Idle.
        app.observe_agent_activity_for_card(
            chat_a,
            Some(crate::agent::Activity::new(
                Provider::Claude,
                ActivityState::Idle,
            )),
        );
        app.sync_decision_inbox_summary();
        assert_eq!(app.decision_queue().pending_count(), 0);
    }

    #[test]
    fn cold_hidden_chat_answered_before_hydration_marks_answered_elsewhere() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (origin, _, _) = add_live_chat(&mut app, "origin");
        let (hidden, target, session) = add_live_chat(&mut app, "cold-hidden");
        drop(app.focus_workspace_card(origin));
        // Only Wake::Activity arrived while hidden (no snapshot requests yet).
        app.observe_agent_activity_for_card(
            hidden,
            Some(crate::agent::Activity::new(
                Provider::Claude,
                ActivityState::Approval,
            )),
        );
        app.sync_decision_inbox_summary();
        drop(app.open_next_decision());
        assert_eq!(app.workspace.focused(), Some(hidden));
        assert_eq!(
            app.decision_inbox.triage.as_ref().unwrap().active.phase,
            TriagePhase::Reviewing
        );
        assert!(
            app.decision_inbox
                .triage
                .as_ref()
                .unwrap()
                .active
                .seen_request_ids
                .is_empty()
        );

        // Hydrated snapshot arrives empty because phone already answered it.
        app.decision_inbox
            .note_requests_observed(session, &[], true);
        assert_eq!(
            app.decision_inbox.triage.as_ref().unwrap().active.phase,
            TriagePhase::AnsweredElsewhere
        );
        let _ = target;
    }

    #[test]
    fn multi_request_conversation_stays_reviewing_until_last_request_and_manual_nav_clears_triage()
    {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (origin, _, _) = add_live_chat(&mut app, "origin");
        let (multi, _, session) = add_live_chat(&mut app, "multi-req");
        let (other, _, _) = add_live_chat(&mut app, "other-pane");
        let req_1 = sample_request(RequestKind::Approval, "r-1", "Allow 1", "cmd 1");
        let req_2 = sample_request(RequestKind::Question, "r-2", "Ask 2", "which?");
        publish_requests(&mut app, multi, vec![req_1.clone(), req_2.clone()]);
        drop(app.focus_workspace_card(origin));

        drop(app.open_next_decision());
        assert_eq!(app.workspace.focused(), Some(multi));
        app.decision_inbox.note_answer_sent(session, "r-1");
        // Answering r-1 while r-2 still exists must stay in Reviewing.
        app.decision_inbox.note_answer_finished(
            session,
            "r-1",
            true,
            &[req_1, req_2.clone()],
            true,
        );
        assert_eq!(
            app.decision_inbox.triage.as_ref().unwrap().active.phase,
            TriagePhase::Reviewing
        );

        // Answering r-2 (even before the daemon removes r-2 from live_requests)
        // transitions cleanly to Answered without flashing "1 more request".
        app.decision_inbox.note_answer_sent(session, "r-2");
        app.decision_inbox
            .note_answer_finished(session, "r-2", true, &[req_2], true);
        assert_eq!(
            app.decision_inbox.triage.as_ref().unwrap().active.phase,
            TriagePhase::Answered
        );

        // Manual navigation away to another pane clears triage cleanly.
        drop(app.focus_workspace_card(other));
        app.sync_decision_inbox_summary();
        assert!(app.decision_inbox.triage.is_none());
    }

    /// The strip counts what the marks show: an agent waiting in a terminal
    /// has its turn after the chats, and around again.
    #[test]
    fn next_decision_reaches_an_agent_waiting_in_a_terminal() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (chat, _, session) = add_live_chat(&mut app, "asks");
        let card = crate::app::tests::terminal_card_state();
        let terminal = card.id;
        Arc::make_mut(&mut app.durable).cards.push(card);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        publish_requests(
            &mut app,
            chat,
            vec![sample_request(RequestKind::Approval, "r", "Allow", "cmd")],
        );
        app.observe_agent_activity_for_card(
            terminal,
            Some(crate::agent::Activity::new(
                Provider::Claude,
                ActivityState::Approval,
            )),
        );
        app.sync_decision_inbox_summary();
        assert_eq!(app.sidebar_state.decisions().pending, 2);
        let queue = app.decision_queue();
        assert_eq!(queue.asking, [terminal]);
        assert_eq!(queue.other_pending_count(session), 1);
        assert_eq!(
            queue.next_waiting(&app.cards_in_sidebar_order(), Some(chat)),
            Some(Step::Agent(&terminal))
        );
        assert_eq!(next_chat(&app, None), Some(session));
        assert_eq!(next_chat(&app, Some(terminal)), Some(session));

        drop(app.focus_workspace_card(chat));
        drop(app.open_next_decision());
        assert_eq!(app.workspace.focused(), Some(terminal));
        drop(app.open_next_decision());
        assert_eq!(app.workspace.focused(), Some(chat));
    }

    /// The order the sidebar shows decides which comes next, a channel the
    /// user moved included, not the order the panes were opened in.
    #[test]
    fn next_decision_follows_the_order_the_sidebar_shows() {
        use crate::model::{ChannelId, ProjectChannel, ProjectId};
        use crate::repository::RepositoryId;
        use crate::sidebar::{SidebarChannel, SidebarProject};
        let mut app = super::super::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        let mut listed = SidebarProject::new(
            project,
            RepositoryId::new(),
            "project".into(),
            "/project".into(),
            Vec::new(),
            Vec::new(),
        );
        let mut chats = Vec::new();
        for ordinal in 0..3 {
            let title = format!("opened {ordinal}");
            let (card, _, session) = add_live_chat(&mut app, &title);
            let id = ChannelId::new();
            Arc::make_mut(&mut app.durable)
                .channels
                .push(ProjectChannel {
                    title_source: Default::default(),
                    id,
                    project_id: project,
                    title: title.clone(),
                    ordinal,
                    shared: false,
                    cards: vec![card],
                    focused: Some(card),
                    checkout: None,
                });
            listed.channels.push(SidebarChannel::new(
                id, title, false, None, false, 1, true, ordinal,
            ));
            publish_requests(
                &mut app,
                card,
                vec![sample_request(RequestKind::Approval, "r", "Allow", "cmd")],
            );
            chats.push((id, card, session));
        }
        app.sidebar_model.projects.push(listed);
        // The newest channel is at the top.
        for (from, to) in [(2, 1), (1, 0), (0, 2)] {
            assert_eq!(next_chat(&app, Some(chats[from].1)), Some(chats[to].2));
        }
        app.sidebar_model.projects[0].navigation_order = [1, 2, 0]
            .map(|at: usize| crate::workspace_model::NavigationItem::Channel(chats[at].0))
            .to_vec();
        for (from, to) in [(1, 2), (2, 0), (0, 1)] {
            assert_eq!(next_chat(&app, Some(chats[from].1)), Some(chats[to].2));
        }
    }

    /// The shortcut goes to the next agent waiting, and when none does, says
    /// so and leaves the user where they are.
    #[test]
    fn the_shortcut_opens_the_next_decision_or_says_nothing_waits() {
        use crate::workspace_widget::GlobalShortcut;
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (idle, _, _) = add_live_chat(&mut app, "idle");
        let (chat, _, _) = add_live_chat(&mut app, "asks");
        publish_requests(
            &mut app,
            chat,
            vec![sample_request(RequestKind::Approval, "r", "Allow", "cmd")],
        );
        drop(app.focus_workspace_card(idle));
        drop(app.update(Message::RunCommand(GlobalShortcut::NextDecision)));
        assert_eq!(app.workspace.focused(), Some(chat));
        assert_eq!(app.decision_inbox.titled, 1, "the window title counts it");
        assert!(app.notices.is_empty());

        publish_requests(&mut app, chat, Vec::new());
        drop(app.focus_workspace_card(idle));
        drop(app.update(Message::RunCommand(GlobalShortcut::NextDecision)));
        assert_eq!(app.workspace.focused(), Some(idle));
        assert_eq!(app.decision_inbox.titled, 0, "the title drops the count");
        assert!(
            app.notices
                .recent()
                .any(|logged| logged.notice.message == "No agent is waiting, failed or unread")
        );
    }

    /// The shortcuts go through every agent to look at, whatever workspace
    /// it is in: waiting, failed, then unread. One read or answered on the
    /// way does not send them back to the start.
    #[test]
    fn the_shortcuts_go_through_waiting_failed_and_unread_and_around() {
        use crate::chat::unfinished::{Chat, FAILED, Fact, Reply};
        use crate::workspace_widget::GlobalShortcut::{NextDecision, PreviousDecision};
        let mut app = super::super::tests::context_inspector_test_app(false);
        let titles = ["unread", "read later", "failed", "asks", "asks too", "idle"];
        let chats = titles.map(|title| add_live_chat(&mut app, title));
        let failed_session = chats[2].2;
        let [unread, later, failed, asks, asks_too, idle] = chats.map(|(card, ..)| card);
        for card in [asks, asks_too] {
            publish_requests(
                &mut app,
                card,
                vec![sample_request(RequestKind::Approval, "r", "Allow", "cmd")],
            );
        }
        let reply = Reply {
            chats: vec![Chat {
                session: failed_session,
                provider: Provider::Claude,
                conversation: None,
                title: None,
                fact: Fact {
                    kind: FAILED.into(),
                    words: "failed".into(),
                    unfinished: true,
                    at_ms: Some(1),
                    detail: None,
                    pull_request: None,
                },
            }],
            ..Reply::default()
        };
        drop(app.update(Message::NotificationUi(
            super::super::notification_ui::Action::Unfinished(reply),
        )));
        // A failure's own news is not another stop.
        for card in [unread, later, failed] {
            app.sidebar_state.observe_card_update(card);
        }
        assert_eq!(app.agents_to_look_at().stop_count(), 5);

        drop(app.focus_workspace_card(idle));
        let go = |app: &mut Cagents, shortcut| {
            drop(app.update(Message::RunCommand(shortcut)));
            app.workspace.focused().unwrap()
        };
        assert_eq!(go(&mut app, NextDecision), asks);
        assert!(app.decision_inbox.triage.is_some(), "it can be answered");
        publish_requests(&mut app, asks, Vec::new());
        assert_eq!(go(&mut app, NextDecision), asks_too);
        assert_eq!(go(&mut app, NextDecision), failed);
        assert_eq!(go(&mut app, NextDecision), unread);
        assert!(!app.sidebar_state.has_card_update(unread), "it was read");
        assert_eq!(go(&mut app, NextDecision), later);
        assert_eq!(go(&mut app, NextDecision), asks_too, "and around");

        // What was read is no longer on the way back.
        assert_eq!(go(&mut app, PreviousDecision), failed);
        assert_eq!(go(&mut app, PreviousDecision), asks_too);
        assert!(app.notices.is_empty());
    }

    /// Has `card` ask for an approval, as an agent out of sight does.
    fn ask(app: &mut Cagents, card: CardId) {
        let request = sample_request(RequestKind::Approval, "r", "Allow", "cmd");
        publish_requests(app, card, vec![request]);
    }

    fn walk(app: &mut Cagents, way: Way) -> CardId {
        drop(app.update(Message::DecisionInbox(Action::Go(way))));
        app.workspace.focused().unwrap()
    }

    /// Whoever starts to wait while the person reads elsewhere is next, once:
    /// left unanswered, it does not hold up the rest.
    #[test]
    fn the_way_turns_aside_to_an_agent_that_starts_to_wait() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let titles = ["asks", "first", "second", "third", "idle"];
        let [asks, first, second, third, idle] =
            titles.map(|title| add_live_chat(&mut app, title).0);
        for card in [first, second, third] {
            app.sidebar_state.observe_card_update(card);
        }
        drop(app.focus_workspace_card(idle));
        assert_eq!(walk(&mut app, Way::Next), first);
        ask(&mut app, asks);
        assert_eq!(walk(&mut app, Way::Next), asks);
        assert_eq!(walk(&mut app, Way::Next), second, "on from where it was");

        // It goes on, and asks again.
        publish_requests(&mut app, asks, Vec::new());
        ask(&mut app, asks);
        assert_eq!(walk(&mut app, Way::Next), asks);
        assert_eq!(walk(&mut app, Way::Next), third);
        assert_eq!(walk(&mut app, Way::Next), asks, "and around");
    }

    /// Agents left waiting on purpose are passed once a round, unless the
    /// person deals with something or goes elsewhere by themselves.
    #[test]
    fn agents_stepped_past_come_up_again_after_the_person_acts() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let titles = ["asks", "asks too", "first", "second", "third", "idle"];
        let [asks, asks_too, first, second, third, idle] =
            titles.map(|title| add_live_chat(&mut app, title).0);
        for card in [asks, asks_too] {
            ask(&mut app, card);
        }
        for card in [first, second, third] {
            app.sidebar_state.observe_card_update(card);
        }
        drop(app.focus_workspace_card(idle));
        for card in [asks, asks_too, first] {
            assert_eq!(walk(&mut app, Way::Next), card);
        }
        app.decision_inbox.note_acted(first);
        for card in [asks, asks_too, second] {
            assert_eq!(walk(&mut app, Way::Next), card);
        }
        drop(app.focus_workspace_card(idle));
        drop(app.focus_workspace_card(second));
        for card in [asks, asks_too, third, asks] {
            assert_eq!(walk(&mut app, Way::Next), card);
        }
    }

    /// Going back from an agent turned aside to returns to where the way was.
    #[test]
    fn the_way_back_from_an_agent_turned_aside_to_is_where_it_was() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let titles = ["asks", "asks too", "first", "second"];
        let [asks, asks_too, first, second] = titles.map(|title| add_live_chat(&mut app, title).0);
        ask(&mut app, asks);
        for card in [first, second] {
            app.sidebar_state.observe_card_update(card);
        }
        drop(app.focus_workspace_card(asks));
        assert_eq!(walk(&mut app, Way::Next), first);
        ask(&mut app, asks_too);
        assert_eq!(walk(&mut app, Way::Next), asks_too);
        app.sidebar_state.observe_card_update(first);
        assert_eq!(walk(&mut app, Way::Previous), first);
        assert_eq!(walk(&mut app, Way::Next), second);
    }

    /// An agent stands where the first of its panes does, whichever of them
    /// was opened.
    #[test]
    fn the_way_goes_on_from_an_agent_and_not_from_the_pane_it_opened() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let titles = ["asks first", "asks last", "asks in two panes"];
        let [first, last, shown] = titles.map(|title| add_live_chat(&mut app, title).0);
        let (mirror, _) = add_mirrored_chat(&mut app, shown);
        Arc::make_mut(&mut app.durable)
            .cards
            .arrange_within(&[first, mirror, last, shown]);
        show_chat(&mut app, mirror, false);
        show_chat(&mut app, shown, true);
        for card in [first, last, shown] {
            ask(&mut app, card);
        }
        let order = app.cards_in_sidebar_order();
        let place = |card: &CardId| order.iter().position(|other| other == card).unwrap();
        assert!([first, mirror, last, shown].is_sorted_by_key(place));

        drop(app.focus_workspace_card(first));
        assert_eq!(walk(&mut app, Way::Next), shown);
        publish_requests(&mut app, shown, Vec::new());
        assert_eq!(walk(&mut app, Way::Next), last);
    }

    /// The order alone: from outside it, a way starts at its own end.
    #[test]
    fn a_way_through_the_stops_goes_around_either_end() {
        let cards = [0; 4].map(|_| CardId::new());
        let to_look_at = ToLookAt {
            queue: DecisionQueue {
                asking: vec![cards[3]],
                failed: vec![cards[2], cards[3]],
                ..DecisionQueue::default()
            },
            unread: vec![cards[1], cards[0]],
        };
        let stops = to_look_at.stops(&cards);
        let opened = |stop: Option<Stop<'_>>| stop.map(|stop| stop.step.cards()[0]);
        let order: Vec<_> = stops.iter().map(|stop| stop.step.cards()[0]).collect();
        assert_eq!(order, [cards[3], cards[2], cards[0], cards[1]]);
        assert_eq!(opened(stop_beside(&stops, None, Way::Next)), Some(cards[3]));
        assert_eq!(
            opened(stop_beside(&stops, None, Way::Previous)),
            Some(cards[1])
        );
        for (at, stop) in stops.iter().enumerate() {
            let beside = |way| opened(stop_beside(&stops, Some(stop.key()), way));
            assert_eq!(beside(Way::Next), Some(order[(at + 1) % 4]));
            assert_eq!(beside(Way::Previous), Some(order[(at + 3) % 4]));
        }
        assert_eq!(stop_beside(&[], None, Way::Next), None);
        assert_eq!(stop_beside(&[], None, Way::Previous), None);
    }

    #[test]
    fn reading_without_answering_and_unrelated_messages_keep_pending_decision_visible() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (card, target, session) = add_live_chat(&mut app, "needs-approval");
        drop(app.focus_workspace_card(card));
        let approval = sample_request(
            RequestKind::Approval,
            "appr-read",
            "Allow command",
            "git status",
        );
        publish_requests(&mut app, card, vec![approval]);

        drop(app.mark_cards_read(vec![card]));
        app.sidebar_state.apply(&SidebarAction::HideReadAttention);

        let handle = app.chat_runtime(target).unwrap().handle().cloned().unwrap();
        let mut next = (**app.chat_runtime(target).unwrap().snapshot_for_test()).clone();
        next.generation = next.generation.saturating_add(1);
        next.items.push(Arc::new(Item {
            started_at: None,
            id: "msg-unrelated".into(),
            role: crate::chat::Role::Assistant,
            content: ItemContent::Text {
                text: "Checking status before proceeding.".into(),
                thinking: false,
                phase: Phase::default(),
            },
            at: None,
        }));
        handle.publish_delta_snapshot_for_test(next);
        app.chat_runtime_mut(target).unwrap().refresh();
        app.sync_decision_inbox_summary();

        let queue = app.decision_queue();
        assert_eq!(queue.pending_count(), 1);
        assert_eq!(queue.entries[0].session, session);
        assert_eq!(app.sidebar_state.decisions().pending, 1);
        assert_eq!(
            app.sidebar_state
                .card_activity(card)
                .map(|activity| activity.state),
            Some(ActivityState::Approval)
        );
    }

    #[test]
    fn answer_submission_revalidates_host_conversation_runtime_exact_request_and_action() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (card, target, session) = add_live_chat(&mut app, "revalidation");
        drop(app.focus_workspace_card(card));
        show_chat(&mut app, card, true);
        let original = sample_request(
            RequestKind::Approval,
            "req-1",
            "Allow Bash",
            "Run `cargo check`",
        );
        publish_requests(&mut app, card, vec![original.clone()]);

        let runtime = app.chat_runtime(target).unwrap();
        let context = runtime.answer_context();
        let valid = AnswerSubmission {
            target,
            host: context.host.clone(),
            session: context.session,
            request: original.into(),
            action: "allow".into(),
        };

        let mut bad_host = valid.clone();
        bad_host.host = Some(HostSessionProof {
            host_session_id: HostSessionId::new("other-host"),
            boot_id: BootId::new("other-boot"),
            host_incarnation: HostIncarnation::new("other-incarnation"),
        });
        assert_eq!(
            app.validate_answer_submission(&bad_host),
            Err(AnswerRejection::HostMismatch)
        );
        let before_commands = app.chat_runtime(target).unwrap().next_command_for_test();
        drop(app.handle_chat_ui(ChatAction::Answer(Box::new(bad_host))));
        assert_eq!(
            app.chat_runtime(target).unwrap().next_command_for_test(),
            before_commands
        );

        let mut bad_session = valid.clone();
        bad_session.session = TerminalId::new();
        assert_eq!(
            app.validate_answer_submission(&bad_session),
            Err(AnswerRejection::ConversationMismatch)
        );

        let mut bad_action = valid.clone();
        bad_action.action = "allowForSession".into();
        assert_eq!(
            app.validate_answer_submission(&bad_action),
            Err(AnswerRejection::ActionUnavailable)
        );

        // Replacement prompt reusing the exact same request.id ("req-1") must
        // be rejected even before Wake::Changed runs.
        let handle = app.chat_runtime(target).unwrap().handle().cloned().unwrap();
        let replacement = sample_request(
            RequestKind::Approval,
            "req-1",
            "Allow Bash",
            "Run `rm -rf /tmp/other`",
        );
        let mut replaced_snap = (**app.chat_runtime(target).unwrap().snapshot_for_test()).clone();
        replaced_snap.generation = replaced_snap.generation.saturating_add(1);
        replaced_snap.requests = vec![replacement.clone()];
        handle.publish_delta_snapshot_for_test(replaced_snap);
        assert_eq!(
            app.validate_answer_submission(&valid),
            Err(AnswerRejection::RequestChanged)
        );
        assert_eq!(
            app.chat_runtime(target).unwrap().snapshot_requests(),
            vec![replacement.clone()].as_slice()
        );

        // Phone answers before Wake::Changed runs: stale click is rejected,
        // request leaves runtime immediately, and triage marks AnsweredElsewhere.
        drop(app.open_next_decision());
        let for_replacement = AnswerSubmission {
            request: replacement.into(),
            ..valid.clone()
        };
        let mut retired_snap = (**app.chat_runtime(target).unwrap().snapshot_for_test()).clone();
        retired_snap.generation = retired_snap.generation.saturating_add(1);
        retired_snap.requests.clear();
        handle.publish_delta_snapshot_for_test(retired_snap);
        assert_eq!(
            app.validate_answer_submission(&for_replacement),
            Err(AnswerRejection::RequestChanged)
        );
        assert!(
            app.chat_runtime(target)
                .unwrap()
                .snapshot_requests()
                .is_empty()
        );
        assert_eq!(
            app.decision_inbox.triage.as_ref().map(|t| t.active.phase),
            Some(TriagePhase::AnsweredElsewhere)
        );
        assert_eq!(app.decision_queue().pending_count(), 0);
        assert_eq!(session, context.session);

        // Fresh live request validates and enqueues Command::Answer.
        let fresh = sample_request(RequestKind::Approval, "req-2", "Allow Edit", "Edit lib.rs");
        publish_requests(&mut app, card, vec![fresh.clone()]);
        let fresh_submission = AnswerSubmission {
            target,
            host: app.chat_runtime(target).unwrap().answer_context().host,
            session,
            request: fresh.into(),
            action: "allow".into(),
        };
        assert_eq!(app.validate_answer_submission(&fresh_submission), Ok(()));
        drop(app.handle_chat_ui(ChatAction::Answer(Box::new(fresh_submission))));
        assert_eq!(
            app.chat_runtime(target).unwrap().next_command_for_test(),
            before_commands + 1
        );
    }

    #[test]
    fn disconnect_retains_needs_refresh_and_reconnect_clears_triage_needs_refresh() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (card, target, session) = add_live_chat(&mut app, "dropping-chat");
        drop(app.focus_workspace_card(card));
        let approval = sample_request(
            RequestKind::Approval,
            "appr-drop",
            "Allow Bash",
            "Run build",
        );
        publish_requests(&mut app, card, vec![approval.clone()]);
        drop(app.open_next_decision());

        let context = app.chat_runtime(target).unwrap().answer_context();
        let submission = AnswerSubmission {
            target,
            host: context.host,
            session: context.session,
            request: approval.into(),
            action: "allow".into(),
        };

        let handle = app.chat_runtime(target).unwrap().handle().cloned().unwrap();
        handle.disconnect_for_test();
        assert_eq!(
            app.validate_answer_submission(&submission),
            Err(AnswerRejection::Disconnected)
        );
        assert_eq!(app.sidebar_state.decisions().pending, 0);
        assert_eq!(app.sidebar_state.decisions().needs_refresh, 1);

        let pending = pending_activity_before_disconnect(
            app.chat_runtime(target).unwrap(),
            app.sidebar_state.card_activity(card),
        );
        app.decision_inbox.note_disconnected(card, session, pending);
        assert_eq!(
            app.decision_inbox.triage.as_ref().unwrap().active.phase,
            TriagePhase::NeedsRefresh
        );
        app.chat_runtime_mut(target)
            .unwrap()
            .set_disconnected_for_test(true);
        Arc::make_mut(
            app.chat_runtime_mut(target)
                .unwrap()
                .snapshot_mut_for_test(),
        )
        .requests
        .clear();
        app.observe_agent_activity_for_card(card, None);
        app.sync_decision_inbox_summary();
        assert_eq!(app.sidebar_state.decisions().needs_refresh, 1);

        // Reconnect with empty requests clears NeedsRefresh and marks
        // AnsweredElsewhere on the active triage bar.
        let new_handle = Arc::new(ClientHandle::fixture(
            app.chat_runtime(target).unwrap().session.clone(),
            Snapshot {
                ready: true,
                ..Snapshot::default()
            },
        ));
        {
            let runtime = app.chat_runtime_mut(target).unwrap();
            runtime.replace_live_connection_for_test(new_handle);
            runtime.set_disconnected_for_test(false);
            runtime.refresh();
        }
        app.decision_inbox.clear_disconnected(session);
        app.decision_inbox
            .note_reconnected(card, session, &[], true);
        app.sync_decision_inbox_summary();
        assert_eq!(app.sidebar_state.decisions().pending, 0);
        assert_eq!(app.sidebar_state.decisions().needs_refresh, 0);
        assert_eq!(
            app.decision_inbox.triage.as_ref().unwrap().active.phase,
            TriagePhase::AnsweredElsewhere
        );
    }

    #[test]
    fn triage_preserves_origin_across_hops_and_returns_to_original_pane() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (origin_card, _, _) = add_live_chat(&mut app, "origin-work");
        let (first_card, _, first_session) = add_live_chat(&mut app, "first-decision");
        let (second_card, _, second_session) = add_live_chat(&mut app, "second-decision");
        publish_requests(
            &mut app,
            first_card,
            vec![sample_request(
                RequestKind::Approval,
                "d-1",
                "Allow Bash",
                "cargo test",
            )],
        );
        publish_requests(
            &mut app,
            second_card,
            vec![sample_request(
                RequestKind::Question,
                "d-2",
                "Pick branch",
                "main or dev?",
            )],
        );
        drop(app.focus_workspace_card(origin_card));
        assert_eq!(app.workspace.focused(), Some(origin_card));

        drop(app.open_next_decision());
        assert_eq!(app.workspace.focused(), Some(first_card));
        let triage = app.decision_inbox.triage.as_ref().expect("triage active");
        assert_eq!(triage.active.session, first_session);
        assert_eq!(triage.active.phase, TriagePhase::Reviewing);
        assert_eq!(triage.origin.as_ref().map(|o| o.card), Some(origin_card));

        app.decision_inbox.note_answer_sent(first_session, "d-1");
        app.decision_inbox
            .note_answer_finished(first_session, "d-1", true, &[], true);
        assert_eq!(
            app.decision_inbox.triage.as_ref().unwrap().active.phase,
            TriagePhase::Answered
        );
        assert_eq!(app.workspace.focused(), Some(first_card));

        drop(app.update_decision_inbox(Action::Next));
        assert_eq!(app.workspace.focused(), Some(second_card));
        let triage = app.decision_inbox.triage.as_ref().unwrap();
        assert_eq!(triage.active.session, second_session);
        assert_eq!(triage.origin.as_ref().map(|o| o.card), Some(origin_card));

        drop(app.update_decision_inbox(Action::Return));
        assert_eq!(app.workspace.focused(), Some(origin_card));
        assert!(app.decision_inbox.triage.is_none());
    }

    #[test]
    fn mirrored_chat_retires_for_whole_conversation_when_visible_mirror_sees_phone_answer() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (card_a, target_a, session) = add_live_chat(&mut app, "mirrored");
        let (card_b, _) = add_mirrored_chat(&mut app, card_a);
        drop(app.focus_workspace_card(card_a));
        show_chat(&mut app, card_b, false);
        show_chat(&mut app, card_a, true);
        let approval = sample_request(RequestKind::Approval, "m-1", "Allow", "Run tests");
        publish_requests(&mut app, card_a, vec![approval]);
        app.observe_agent_activity_for_card(
            card_b,
            Some(crate::agent::Activity::new(
                Provider::Claude,
                ActivityState::Approval,
            )),
        );
        assert_eq!(app.decision_queue().pending_count(), 1);

        let handle = app
            .chat_runtime(target_a)
            .unwrap()
            .handle()
            .cloned()
            .unwrap();
        let mut next = (**app.chat_runtime(target_a).unwrap().snapshot_for_test()).clone();
        next.generation = next.generation.saturating_add(1);
        next.requests.clear();
        handle.publish_delta_snapshot_for_test(next);

        let queue = app.decision_queue();
        assert_eq!(queue.pending_count(), 0);
        assert!(queue.entry_for_session(session).is_none());
    }

    #[test]
    fn command_palette_next_decision_tracks_live_count_and_preserves_selection() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (first_card, _, _) = add_live_chat(&mut app, "first-chat");
        let (second_card, _, _) = add_live_chat(&mut app, "second-chat");
        publish_requests(
            &mut app,
            first_card,
            vec![sample_request(
                RequestKind::Approval,
                "p-1",
                "Allow Bash",
                "ls",
            )],
        );
        publish_requests(
            &mut app,
            second_card,
            vec![sample_request(
                RequestKind::Question,
                "p-2",
                "Which port?",
                "8080 or 3000?",
            )],
        );

        drop(app.update(Message::RunCommand(
            crate::workspace_widget::GlobalShortcut::CommandPalette,
        )));
        drop(
            app.update(Message::Palette(super::super::palette_ui::Action::Query(
                "next decision".into(),
            ))),
        );
        let offered = |app: &Cagents, label: &str| {
            app.palette_entries()
                .iter()
                .any(|(offered, ..)| offered == label)
        };
        assert!(offered(&app, "Next agent to look at (2)"));
        // The second goes from waiting to finished, then is read.
        publish_requests(&mut app, second_card, Vec::new());
        app.refresh_palette();
        assert_eq!(app.agents_to_look_at().unread, [second_card]);
        assert!(offered(&app, "Next agent to look at (2)"));
        drop(app.mark_cards_read(vec![second_card]));
        app.refresh_palette();
        assert!(offered(&app, "Next agent to look at (1)"));
        drop(app.update(Message::Palette(super::super::palette_ui::Action::Submit)));
        assert_eq!(app.workspace.focused(), Some(first_card));
        assert!(app.decision_inbox.triage.is_some());
    }
}
