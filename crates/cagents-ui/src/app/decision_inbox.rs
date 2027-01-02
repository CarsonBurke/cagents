//! Current-host decision queue projection, the way through it, and strict
//! answer-submission revalidation for native chat requests (#8260).
//!
//! Pending decisions are owned by the live conversation runtime, never by
//! notice acknowledgement: reading a pane retires unread indicators without
//! clearing a live pending decision, mirrored conversations count once in
//! workspace order, unstructured terminal waits remain open-only, and dropped
//! connections retain a `NeedsRefresh` entry until reconnected state confirms
//! whether the decision still awaits an answer.

use super::chat_ui::{AnswerSubmission, Runtime};
use super::*;
use crate::agent::ActivityState;
use std::collections::{HashMap, HashSet};

/// Tracks disconnected pending conversations (`NeedsRefresh`), the cached
/// projected decision queue, and how far the person has come through it.
#[derive(Default, Debug)]
pub(super) struct State {
    disconnected_pending: HashMap<TerminalId, ActivityState>,
    cached_queue: DecisionQueue,
    /// Chats that said they wait on the person while `cached_queue` had no
    /// entry for them yet: one on screen counts by its snapshot, which follows
    /// that word a moment later. Should it leave the screen in between, it
    /// counts by its word alone, and nothing it publishes says so.
    uncounted: HashSet<CardId>,
    /// How many waiting agents the window title last counted.
    pub(super) titled: usize,
    /// How far a [`Way`] through the agents to look at has come, until the
    /// person goes elsewhere without it; see [`Cagents::walk_goes_on`].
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
    /// The person sent something to the agent in `card`. Having dealt with
    /// that, they are led to whatever waits for them, also what they passed.
    pub(super) fn note_acted(&mut self, card: CardId) {
        if let Some(pass) = self.pass.as_mut().filter(|pass| pass.card == card) {
            pass.seen.clear();
        }
    }

    /// Records a pending-decision marker when a chat connection drops so the
    /// conversation remains tracked as `NeedsRefresh` until live state returns
    /// or every open card for that conversation closes.
    pub(super) fn note_disconnected(
        &mut self,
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
    }

    /// Clears any disconnected-pending marker once live state arrives from the
    /// daemon (snapshot, activity, or reconnect) or the conversation resets.
    pub(super) fn clear_disconnected(&mut self, session: TerminalId) {
        self.disconnected_pending.remove(&session);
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
    /// answered in their own way.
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
    /// A pane of each conversation stopped by a usage limit (unread, or not
    /// continuing by itself) and not in `queue`.
    limited: Vec<CardId>,
    /// A pane of each conversation with an unread run of unknown outcome and
    /// not in `queue` or `limited`.
    unconfirmed: Vec<CardId>,
    /// A pane of each conversation at rest that has something unread and is
    /// not in `queue`, `limited`, or `unconfirmed`.
    unread: Vec<CardId>,
}

/// Why an agent is one to look at, the most pressing first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Need {
    Waiting,
    /// It waited when its connection dropped.
    Refresh,
    Failed,
    /// A provider usage limit stops the agent until it resets.
    Limited,
    /// Its run ended without its provider saying how.
    Unconfirmed,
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

    fn waits(&self, card: CardId) -> bool {
        self.queue.asking.contains(&card)
            || self
                .queue
                .entries
                .iter()
                .any(|entry| entry.cards.contains(&card))
    }

    /// Each agent to look at once, for the most pressing of what it needs.
    fn steps(&self) -> impl Iterator<Item = (Need, Step<'_>)> {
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
                    .filter(move |&&card| !self.waits(card))
                    .map(agents(Need::Failed)),
            )
            .chain(
                self.limited
                    .iter()
                    .filter(move |&&card| !self.waits(card) && !self.queue.failed.contains(&card))
                    .map(agents(Need::Limited)),
            )
            .chain(
                self.unconfirmed
                    .iter()
                    .filter(move |&&card| {
                        !self.waits(card)
                            && !self.queue.failed.contains(&card)
                            && !self.limited.contains(&card)
                    })
                    .map(agents(Need::Unconfirmed)),
            )
            .chain(
                self.unread
                    .iter()
                    .filter(move |&&card| {
                        !self.waits(card)
                            && !self.queue.failed.contains(&card)
                            && !self.limited.contains(&card)
                            && !self.unconfirmed.contains(&card)
                    })
                    .map(agents(Need::Unread)),
            )
    }

    /// Every agent to look at, across all workspaces: those waiting for the
    /// user, those that failed, those out of usage, those with an unread run
    /// of unknown outcome, then those with something unread, each in `order`,
    /// the sidebar's.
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
        && !runtime.is_behind()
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
    TransientNotice::success(
        Raised::Asked,
        "No agent is waiting, failed or out of usage, has an unknown outcome or is unread",
    )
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
    /// checkout's, and after the projects those outside all of them. A pane may
    /// come more than once; its first place is the one that counts. Panes no
    /// row leads to come last.
    fn cards_in_sidebar_order(&self) -> Vec<CardId> {
        use crate::sidebar::SelectionRow;
        // The bots that work in no one project stand over the projects, and
        // each other over the channels of its own.
        let mut theirs: HashMap<_, Vec<_>> = HashMap::new();
        if !self.sidebar_model.bots.is_empty() {
            for card in &self.durable.cards {
                if let Some(bot) = self.card_bot_place(card.id) {
                    theirs.entry(bot).or_default().push(card.id);
                }
            }
        }
        let mut order: Vec<_> = self
            .sidebar_model
            .bots
            .iter()
            .filter(|bot| bot.project.is_none())
            .filter_map(|bot| theirs.remove(&bot.id))
            .flatten()
            .collect();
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
                    SelectionRow::Bot(id) => order.extend(theirs.remove(&id).unwrap_or_default()),
                    SelectionRow::Project(_) | SelectionRow::Worktree(..) => {}
                }
            }
        }
        order.extend(self.sidebar_model.other_folders.iter().map(|card| card.id));
        order.extend(self.durable.cards.iter().map(|card| card.id));
        order
    }

    /// Every open current-host card: by project, then channel, then the panes
    /// outside channels, then any others in `durable.cards` order. Which comes
    /// next is decided by [`Self::cards_in_sidebar_order`].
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
        // A long-lived workspace holds far more closed cards than open ones.
        for card in &self.durable.cards {
            if card.existence.is_open() {
                push_card(card.id);
            }
        }
        ordered
    }

    /// Projects all distinct current-host native chat conversations awaiting a
    /// structured decision, preserving Attention/workspace order and
    /// deduplicating mirrored panes by conversation (`TerminalId`).
    pub(super) fn decision_queue(&self) -> DecisionQueue {
        self.decision_queue_of(&self.ordered_open_current_host_cards())
    }

    /// [`Self::decision_queue`] of the cards
    /// [`Self::ordered_open_current_host_cards`] lists.
    fn decision_queue_of(&self, open: &[&CardState]) -> DecisionQueue {
        let focused = self.workspace.focused();
        let mut order: Vec<TerminalId> = Vec::new();
        let mut mirrors: HashMap<TerminalId, Vec<CardId>> = HashMap::new();

        for card in open {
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
            // A web page's question has its tab's and its channel's mark, but
            // these are the agents that wait.
            if attention.waits_on_user()
                && attention.pages == 0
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

    /// Every agent to look at: those of [`Self::decision_queue`], those
    /// stopped by a usage limit that are unread or won't continue by
    /// themselves, those with an unread run of unknown outcome, and those
    /// with something unread.
    pub(super) fn agents_to_look_at(&self) -> ToLookAt {
        let open = self.ordered_open_current_host_cards();
        let queue = self.decision_queue_of(&open);
        let mut told: HashSet<TerminalId> = self.waiting_conversations(&queue).collect();
        told.extend(queue.failed.iter().filter_map(|&card| self.shown_in(card)));
        let mut seen_cards: HashSet<CardId> = queue
            .entries
            .iter()
            .flat_map(|entry| entry.cards.iter().copied())
            .chain(queue.asking.iter().copied())
            .chain(queue.failed.iter().copied())
            .collect();
        let attention: Vec<_> = open
            .iter()
            .map(|&card| (card, self.sidebar_state.card_attention(card.id)))
            .collect();
        let mut claim = |card: &CardState| {
            if seen_cards.contains(&card.id) {
                return false;
            }
            if conversation(card).is_some_and(|session| !told.insert(session)) {
                return false;
            }
            seen_cards.insert(card.id);
            true
        };
        let mut limited = Vec::new();
        let mut unconfirmed = Vec::new();
        let mut unread = Vec::new();
        for &(card, summary) in &attention {
            if summary.limited > summary.usage_wait && claim(card) {
                limited.push(card.id);
            }
        }
        for &(card, summary) in &attention {
            if summary.unconfirmed != 0 && claim(card) {
                unconfirmed.push(card.id);
            }
        }
        for &(card, summary) in &attention {
            // Work in progress has more to say once it ends.
            if summary.unread != 0 && summary.working == 0 && claim(card) {
                unread.push(card.id);
            }
        }
        ToLookAt {
            queue,
            limited,
            unconfirmed,
            unread,
        }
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
                // Only a chat on screen actively receives
                // ServerMessage::ChatChanged updates. Hidden runtimes (warm or
                // cold), and one shown again until it has read what it missed,
                // hold a frozen snapshot while relying on Wake::Activity, so
                // they must never override or ghost-pin live activity.
                if let Some(resident) = runtime.and_then(Runtime::live_snapshot) {
                    any_hydrated_visible = true;
                    let replace = latest_hydrated_snapshot.as_ref().is_none_or(|existing| {
                        resident.generation > existing.generation
                            || (resident.generation == existing.generation
                                && resident.open_requests().len() > existing.open_requests().len())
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
                    && !runtime.is_behind()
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
                let requests = snapshot.open_requests();
                let leading = crate::chat::leading_request(requests)?;
                (DecisionStatus::Pending, leading.wait(), requests.len())
            } else if let Some(activity) = hidden_activity {
                (DecisionStatus::Pending, activity, 0)
            } else {
                return None;
            }
        } else {
            // It waits as it did while its connection is only a moment gone.
            let status = if cards.iter().any(|card| self.chat_reconnects_quietly(*card)) {
                DecisionStatus::Pending
            } else {
                DecisionStatus::NeedsRefresh
            };
            if let Some((activity, count)) = disconnected_requests {
                (status, activity, count)
            } else {
                let activity = self.decision_inbox.disconnected_activity(session)?;
                (status, activity, 0)
            }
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

    /// Synchronizes cached decision queue and sidebar decision counts.
    pub(super) fn sync_decision_inbox_summary(&mut self) {
        let open = self.ordered_open_current_host_cards();
        let open_sessions: HashSet<TerminalId> = open
            .iter()
            .filter_map(|card| match &card.kind {
                CardKind::Chat(session) => Some(session.id),
                _ => None,
            })
            .collect();
        // It reads only what open conversations left, so what is pruned
        // after it was never in it.
        let queue = self.decision_queue_of(&open);
        self.decision_inbox.prune_open(&open_sessions);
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
    /// waits has yet to be counted.
    fn decision_inbox_outdated_by(&self, card: CardId, session: TerminalId) -> bool {
        let focused = self.workspace.focused();
        !self.decision_inbox.uncounted.is_empty()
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
                            .is_some_and(|(resident, _)| !resident.open_requests().is_empty())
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
    /// waits and stays where the user is. Starts no unrelated providers.
    pub(super) fn open_next_decision(&mut self) -> Task<Message> {
        if !self.can_navigate_for_decision() {
            return Task::none();
        }
        let queue = self.decision_queue();
        let order = self.cards_in_sidebar_order();
        let focused = self.workspace.focused();
        let card = match queue.next_waiting(&order, focused) {
            Some(Step::Agent(&card)) => Some(card),
            Some(Step::Chat(entry)) => Some(entry.card),
            None => queue
                .next_needs_refresh(&order, focused)
                .map(|entry| entry.card),
        };
        let Some(card) = card else {
            self.sidebar_state.set_decisions(queue.summary());
            self.decision_inbox.cached_queue = queue;
            self.status = Some(none_waiting_notice());
            return Task::none();
        };
        let focus = self.focus_attention_card(card);
        self.sync_decision_inbox_summary();
        focus
    }

    /// The person chose the pane `focused`, or none. A walk ends where they go
    /// elsewhere by themselves.
    pub(super) fn end_walk_away_from(&mut self, focused: Option<CardId>) {
        let ends = self
            .decision_inbox
            .pass
            .as_ref()
            .is_some_and(|pass| !self.walk_goes_on(pass.card, focused));
        if ends {
            self.decision_inbox.pass = None;
        }
    }

    /// Whether a walk that last opened `walked` goes on from there while the
    /// person is in `focused`: in that pane, or in one beside it that shows no
    /// conversation, such as a comparison, a file or a pull request. Beside it
    /// is in its channel, where a pane opened from it is filed also while the
    /// window shows its workspace. For an agent in no channel, it is on the
    /// strip with it or filed in the same view, as one that took the agent's
    /// slot in the workspace is.
    fn walk_goes_on(&self, walked: CardId, focused: Option<CardId>) -> bool {
        let Some(focused) = focused else {
            return false;
        };
        let open = self
            .card_state(walked)
            .is_some_and(|card| card.existence.is_open())
            && !self.closes_out_of_sight(walked)
            && !self.put_away.holds(walked);
        if !open {
            return false;
        }
        if focused == walked {
            return true;
        }
        let reads = self
            .card_state(focused)
            .is_some_and(|card| conversation(card).is_none());
        if !reads {
            return false;
        }
        let mut channels = channels_holding(&self.durable.channels, walked).peekable();
        if channels.peek().is_some() {
            channels.any(|channel| channel.cards.contains(&focused))
        } else {
            let on_strip = |card: CardId| self.workspace.card(card).is_some();
            let view = |card: CardId| {
                let state = self.card_state(card)?;
                channels_holding(&self.durable.channels, card)
                    .next()
                    .is_none()
                    .then(|| self.unchanneled_card_worktree(state))
                    .flatten()
            };
            (on_strip(walked) && on_strip(focused))
                || view(walked).is_some_and(|walked| view(focused) == Some(walked))
        }
    }

    /// Goes to the next agent to look at, or the one before, in any
    /// workspace: those waiting for the user first, then those that failed,
    /// then those out of usage, then those with an unread run of unknown
    /// outcome, then those with something unread. The way on turns aside to an
    /// agent that waits and was not come by yet, and goes on from where it was
    /// after it. Says so when there is none to look at.
    pub(super) fn open_agent_beside(&mut self, way: Way) -> Task<Message> {
        if !self.can_navigate_for_decision() {
            return Task::none();
        }
        let to_look_at = self.agents_to_look_at();
        let order = self.cards_in_sidebar_order();
        let stops = to_look_at.stops(&order);
        // Where the person is: a pane the pointer only passed over is not it.
        // If the pane they chose closed while the pointer was over another,
        // they have gone nowhere since, so they are where the walk was.
        let on_strip = |card: &CardId| self.workspace.card(*card).is_some();
        let chosen = self.placement_anchor().filter(on_strip).or_else(|| {
            let pass = self.decision_inbox.pass.as_ref()?;
            Some(pass.card).filter(on_strip)
        });
        // The agent the walk opened may have closed since, without the focus
        // moving.
        let pass = self
            .decision_inbox
            .pass
            .take()
            .filter(|pass| self.walk_goes_on(pass.card, chosen));
        // From a pane beside that agent, the way goes on as from the agent.
        let at = pass.as_ref().map(|pass| pass.card).or(chosen);
        let here = at.and_then(|card| stops.iter().find(|stop| stop.shows(card)));
        let (from, was_aside, mut seen) = match pass {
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
        // One that began to wait while the person read beside it was not come
        // by yet.
        seen.extend(
            here.filter(|stop| at == chosen && stop.need == Need::Waiting)
                .and_then(conversation_at),
        );
        let beside = if was_aside {
            // The agent turned aside to is not on the way, and the way back
            // from it is to where the walk was.
            let mut others = stops.clone();
            others.retain(|stop| at.is_none_or(|card| !stop.shows(card)));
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
                let card = entry.card;
                (card, self.focus_attention_card(card))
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
                (card, Task::batch([focus, read]))
            }
        };
        self.sync_decision_inbox_summary();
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
            let (state, background) = (live.activity(), live.background());
            self.observe_agent_status_for_card(
                target.card,
                Some(crate::agent::Activity::new(provider, state)),
                background,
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
pub(super) mod tests {
    use super::*;
    use crate::agent::Provider;
    use crate::app::chat_ui::{Action as ChatAction, AnswerSubmission, Target};
    use crate::chat::client::ClientHandle;
    use crate::chat::{Choice, Field, Item, ItemContent, Phase, Request, RequestKind, Snapshot};
    use crate::model::{
        BootId, CardKind, ChannelId, HostIncarnation, HostSessionId, ProjectChannel, ProjectId,
    };

    /// The chat "Next decision" opens from the pane `focused`.
    fn next_chat(app: &Cagents, focused: Option<CardId>) -> Option<TerminalId> {
        let queue = app.decision_queue();
        match queue.next_waiting(&app.cards_in_sidebar_order(), focused)? {
            Step::Chat(entry) => Some(entry.session),
            Step::Agent(_) => None,
        }
    }

    pub(in crate::app) fn sample_request(
        kind: RequestKind,
        id: &str,
        title: &str,
        description: &str,
    ) -> Request {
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

    /// A question stays on the pane when its provider exits, and leads nobody
    /// to it any more: no answer can reach it.
    #[test]
    fn a_question_whose_provider_exited_is_no_decision() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (chat, target, session) = add_live_chat(&mut app, "asking");
        show_chat(&mut app, chat, true);
        let ask = sample_request(RequestKind::Approval, "first", "Run", "cargo test");
        publish_requests(&mut app, chat, vec![ask]);
        assert_eq!(app.sidebar_state.decisions().pending, 1);

        let runtime = app.chat_runtime(target).unwrap();
        let handle = runtime.handle().cloned().expect("live handle");
        let mut next = (**runtime.snapshot_for_test()).clone();
        next.generation = next.generation.saturating_add(1);
        next.exited = true;
        handle.publish_delta_snapshot_for_test(next);
        handle.observe_activity_for_test(ActivityState::Unknown);
        app.chat_runtime_mut(target).unwrap().refresh();
        let (state, background) = handle.take_activity();
        let activity = app.chat_runtime(target).unwrap().observed_activity(state);
        app.observe_agent_status_for_card(chat, Some(activity), background);
        app.sync_decision_inbox_for(chat, session);
        assert_eq!(app.sidebar_state.decisions().pending, 0);
        assert!(app.decision_queue().entries.is_empty());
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

    /// Shown again, such a chat has its page at once and holds that request
    /// until it is told what it missed. Nobody has to answer it meanwhile, nor
    /// where its connection ends before it is told.
    #[test]
    fn a_chat_answered_elsewhere_asks_for_nothing_when_it_is_shown_again() {
        for lost in [false, true] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            let (asking, target, session) = add_live_chat(&mut app, "asking");
            show_chat(&mut app, asking, true);
            let request = sample_request(RequestKind::Approval, "first", "Run", "cargo test");
            publish_requests(&mut app, asking, vec![request]);
            show_chat(&mut app, asking, false);
            report_activity(&mut app, asking, ActivityState::Idle);

            show_chat(&mut app, asking, true);
            app.sync_decision_inbox_for(asking, session);
            let runtime = app.chat_runtime(target).unwrap();
            assert_eq!(runtime.snapshot_requests().len(), 1, "it is on its page");
            assert!(!runtime.is_hydrated_live());
            assert_eq!(app.sidebar_state.decisions().pending, 0);
            assert_eq!(app.decision_queue().pending_count(), 0);

            if lost {
                let handle = runtime.handle().cloned().unwrap();
                handle.disconnect_for_test();
                let pending = pending_activity_before_disconnect(
                    app.chat_runtime(target).unwrap(),
                    app.sidebar_state.card_activity(asking),
                );
                assert_eq!(pending, None);
                app.sync_decision_inbox_summary();
                assert_eq!(app.sidebar_state.decisions().needs_refresh, 0);
                continue;
            }
            publish_requests(&mut app, asking, Vec::new());
            assert!(app.chat_runtime(target).unwrap().is_hydrated_live());
            assert_eq!(app.sidebar_state.decisions().pending, 0);
            // From here on it says so itself, ahead of its mark.
            let request = sample_request(RequestKind::Approval, "second", "Run", "cargo run");
            publish_requests(&mut app, asking, vec![request]);
            assert_eq!(app.sidebar_state.decisions().pending, 1);
        }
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
        app.decision_inbox.note_disconnected(session, pending);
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

    /// The count is what the marks show: an agent waiting in a terminal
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
        assert!(app.notices.recent().any(|logged| {
            logged.notice.message
                == "No agent is waiting, failed or out of usage, has an unknown outcome or is unread"
        }));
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
                    restarted_at_ms: None,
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
        drop(app.update(Message::DecisionInbox(way)));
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
        app.refresh_sidebar_channels();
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

    /// Files the panes in channels of one project, the oldest first.
    fn file_in_channels<const N: usize>(
        app: &mut Cagents,
        channels: [(&str, Vec<CardId>); N],
    ) -> [ChannelId; N] {
        let project = ProjectId::new();
        let ids = [(); N].map(|()| ChannelId::new());
        Arc::make_mut(&mut app.durable).channels = ids
            .into_iter()
            .zip(channels)
            .zip(0..)
            .map(|((id, (title, cards)), ordinal)| ProjectChannel {
                title_source: Default::default(),
                id,
                project_id: project,
                title: title.into(),
                ordinal,
                shared: true,
                focused: cards.first().copied(),
                cards,
                checkout: None,
            })
            .collect();
        app.sidebar_model
            .projects
            .push(crate::sidebar::SidebarProject::new(
                project,
                crate::repository::RepositoryId::new(),
                "project".into(),
                "/project".into(),
                vec![crate::sidebar::SidebarWorktree::from_durable(
                    crate::model::WorktreeId::new(),
                    "/project".into(),
                    Some("main".into()),
                )],
                Vec::new(),
            ));
        app.refresh_sidebar_channels();
        ids
    }

    /// Opens a file pane from the pane `opener`, as one of a chat's edits does.
    fn read_beside(app: &mut Cagents, opener: CardId) -> CardId {
        let folder = PathBuf::from("/project");
        let (file, load) =
            app.add_repository_card(ProjectId::new(), folder.clone(), folder, Some(opener));
        drop(load);
        assert_eq!(app.workspace.focused(), Some(file));
        file
    }

    /// Reading what an agent made, in panes beside it, keeps the place in the
    /// walk, either way.
    #[test]
    fn the_way_goes_on_from_a_pane_read_beside_the_agent() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let titles = ["asks", "first", "second", "third", "idle"];
        let [asks, first, second, third, idle] =
            titles.map(|title| add_live_chat(&mut app, title).0);
        ask(&mut app, asks);
        for card in [first, second, third] {
            app.sidebar_state.observe_card_update(card);
        }
        drop(app.focus_workspace_card(idle));
        assert_eq!(walk(&mut app, Way::Next), asks);
        assert_eq!(walk(&mut app, Way::Next), first);

        let file = read_beside(&mut app, first);
        assert_eq!(walk(&mut app, Way::Next), second, "from a file just opened");

        let (review, opened) = app.add_pull_requests_card("/project".into());
        drop(opened);
        assert_eq!(app.workspace.focused(), Some(review));
        drop(app.focus_workspace_card(second));
        drop(app.focus_workspace_card(file));
        assert_eq!(walk(&mut app, Way::Next), third, "there and back again");

        drop(app.focus_workspace_card(review));
        for card in [second, idle] {
            app.sidebar_state.observe_card_update(card);
        }
        assert_eq!(walk(&mut app, Way::Previous), second, "and the way back");
        drop(app.focus_workspace_card(review));
        assert_eq!(walk(&mut app, Way::Previous), asks);
    }

    /// Closing what was read beside an agent goes back to the agent, not on to
    /// the chat after it, which stays unread, and the walk goes on from there.
    #[test]
    fn the_way_goes_on_once_a_pane_beside_the_agent_closes() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let titles = ["asks", "first", "second", "third", "idle"];
        let [asks, first, second, third, idle] =
            titles.map(|title| add_live_chat(&mut app, title).0);
        ask(&mut app, asks);
        for card in [first, second, third] {
            app.sidebar_state.observe_card_update(card);
        }
        drop(app.focus_workspace_card(idle));
        assert_eq!(walk(&mut app, Way::Next), asks);

        let opens: [fn(&mut Cagents, CardId) -> CardId; 2] = [read_beside, |app, _| {
            let (review, opened) = app.add_pull_requests_card("/project".into());
            drop(opened);
            review
        }];
        for ((agent, after), open) in [(first, second), (second, third)].into_iter().zip(opens) {
            assert_eq!(walk(&mut app, Way::Next), agent);
            let read = open(&mut app, agent);
            let strip: Vec<_> = app.workspace.order().collect();
            assert!(strip.windows(3).any(|panes| panes == [agent, read, after]));

            drop(app.begin_card_close(read));
            drop(app.update(Message::CommitClose(read)));
            assert!(!app.card_state(read).unwrap().existence.is_open());
            assert_eq!(app.workspace.focused(), Some(agent));
            assert!(app.sidebar_state.has_card_update(after), "still unread");
        }
        assert_eq!(walk(&mut app, Way::Next), third);
    }

    /// The pointer resting on another chat, where focus follows it, is not
    /// going there: the walk goes on from the pane last chosen, also once that
    /// pane has closed.
    #[test]
    fn the_way_goes_on_while_the_pointer_is_over_another_chat() {
        let hover = |app: &mut Cagents, card| {
            drop(app.update(Message::Viewport {
                generation: app.workspace_view_generation,
                event: WorkspaceViewportEvent::PointerEntered(card),
            }));
            assert_eq!(app.workspace.focused(), Some(card));
        };
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.settings.focus_follows_mouse = true;
        let titles = [
            "asks", "first", "second", "third", "fourth", "fifth", "sixth", "idle",
        ];
        let [asks, first, second, third, fourth, fifth, sixth, idle] =
            titles.map(|title| add_live_chat(&mut app, title).0);
        ask(&mut app, asks);
        for card in [first, second, third, fourth, fifth, sixth] {
            app.sidebar_state.observe_card_update(card);
        }
        drop(app.focus_workspace_card(idle));
        assert_eq!(walk(&mut app, Way::Next), asks);
        assert_eq!(walk(&mut app, Way::Next), first);

        hover(&mut app, idle);
        assert_eq!(walk(&mut app, Way::Next), second, "from the agent");
        read_beside(&mut app, second);
        hover(&mut app, idle);
        assert_eq!(walk(&mut app, Way::Next), third, "from a file beside it");
        for (agent, over, next) in [(third, idle, fourth), (fourth, fourth, fifth)] {
            let file = read_beside(&mut app, agent);
            hover(&mut app, over);
            drop(app.begin_card_close(file));
            drop(app.update(Message::CommitClose(file)));
            assert!(!app.card_state(file).unwrap().existence.is_open());
            assert_eq!(app.workspace.focused(), Some(over));
            assert_eq!(walk(&mut app, Way::Next), next, "after the file closed");
        }

        // A press there is going there, with one more still to come.
        hover(&mut app, idle);
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::PointerFocused {
                card: idle,
                primary: true,
            },
        }));
        assert_eq!(walk(&mut app, Way::Next), asks);
    }

    /// In no channel, a pane that took the agent's place on the strip, as it
    /// takes its slot in the workspace, is beside it by the view it is in.
    #[test]
    fn the_way_goes_on_from_a_pane_that_took_the_agents_place() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let titles = ["asks", "first", "second", "idle"];
        let [asks, first, second, idle] = titles.map(|title| add_live_chat(&mut app, title).0);
        ask(&mut app, asks);
        for card in [first, second] {
            app.sidebar_state.observe_card_update(card);
        }
        drop(app.focus_workspace_card(idle));
        assert_eq!(walk(&mut app, Way::Next), asks);
        assert_eq!(walk(&mut app, Way::Next), first);
        let agent = app.card_state(first).unwrap();
        let folder = app.unchanneled_card_worktree(agent).unwrap().to_path_buf();
        let (file, load) =
            app.add_repository_card(ProjectId::new(), folder.clone(), folder, Some(first));
        drop(load);
        let update = app.workspace.remove_cards(&HashSet::from([first]));
        drop(app.apply_viewport(update, true, DurableChange::None));
        assert_eq!(app.workspace.focused(), Some(file));
        assert_eq!(walk(&mut app, Way::Next), second);
    }

    /// Whoever starts to wait while the person reads beside an agent is next,
    /// also that agent itself, and the walk then goes on from its place.
    #[test]
    fn the_way_turns_aside_from_a_pane_read_beside_the_agent() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let titles = ["asks", "first", "second", "third", "idle"];
        let [asks, first, second, third, idle] =
            titles.map(|title| add_live_chat(&mut app, title).0);
        for card in [first, second, third] {
            app.sidebar_state.observe_card_update(card);
        }
        drop(app.focus_workspace_card(idle));
        assert_eq!(walk(&mut app, Way::Next), first);
        read_beside(&mut app, first);
        ask(&mut app, asks);
        assert_eq!(walk(&mut app, Way::Next), asks);
        let file = read_beside(&mut app, asks);
        assert_eq!(walk(&mut app, Way::Next), second, "on from where it was");

        drop(app.focus_workspace_card(file));
        ask(&mut app, second);
        assert_eq!(walk(&mut app, Way::Next), second, "it asks by now");
        drop(app.focus_workspace_card(file));
        assert_eq!(walk(&mut app, Way::Next), third);
    }

    /// Going to another agent ends a walk, also one just started, and so does
    /// closing the agent it had opened.
    #[test]
    fn the_way_starts_over_after_another_agent_or_a_closed_one() {
        let leaves: [fn(&mut Cagents, CardId, CardId); 3] = [
            |app, _, idle| drop(app.focus_workspace_card(idle)),
            |app, _, _| {
                add_live_chat(app, "new");
            },
            |app, walked, _| app.put_away.restore(vec![walked]),
        ];
        for (at, leave) in leaves.into_iter().enumerate() {
            let mut app = super::super::tests::context_inspector_test_app(false);
            let titles = ["asks", "first", "second", "idle"];
            let [asks, first, second, idle] = titles.map(|title| add_live_chat(&mut app, title).0);
            ask(&mut app, asks);
            for card in [first, second] {
                app.sidebar_state.observe_card_update(card);
            }
            drop(app.focus_workspace_card(idle));
            assert_eq!(walk(&mut app, Way::Next), asks);
            assert_eq!(walk(&mut app, Way::Next), first);
            let file = read_beside(&mut app, first);
            leave(&mut app, first, idle);
            drop(app.focus_workspace_card(file));
            assert_eq!(walk(&mut app, Way::Next), asks, "after {at}");
        }
    }

    /// Only the panes of the agent's own channel go with it.
    #[test]
    fn the_way_goes_on_within_a_channel_and_ends_outside_it() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let titles = ["asks", "first", "second", "third", "elsewhere"];
        let [asks, first, second, third, elsewhere] =
            titles.map(|title| add_live_chat(&mut app, title).0);
        // The sidebar shows the newest channel first.
        let [there, too, home] = file_in_channels(
            &mut app,
            [
                ("There", vec![elsewhere]),
                ("Too", vec![second, third]),
                ("Home", vec![asks, first]),
            ],
        );
        ask(&mut app, asks);
        for card in [first, second, third] {
            app.sidebar_state.observe_card_update(card);
        }
        drop(app.navigate_to_channel(home));
        drop(app.focus_workspace_card(asks));
        assert_eq!(walk(&mut app, Way::Next), first);
        read_beside(&mut app, first);
        assert_eq!(walk(&mut app, Way::Next), second);
        assert_eq!(app.durable.active_channel, Some(too));

        let file = read_beside(&mut app, second);
        drop(app.navigate_to_channel(there));
        assert_eq!(app.workspace.focused(), Some(elsewhere));
        drop(app.navigate_to_channel(too));
        drop(app.focus_workspace_card(file));
        assert_eq!(walk(&mut app, Way::Next), asks);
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
            ..ToLookAt::default()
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

    /// A chat stopped by a usage limit has no failure mark once the limit
    /// replaces it, and still needs looking at after its update is read.
    #[test]
    fn a_read_out_of_usage_chat_is_visited_by_agents_to_look_at() {
        use crate::chat::unfinished::{Chat, FAILED, Fact, Reply};
        use crate::terminal_ipc::named::{LimitWaitState, LimitWaitView};
        use crate::workspace_widget::GlobalShortcut::NextDecision;
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (idle, _, _) = add_live_chat(&mut app, "idle");
        let (limited, _, limited_session) = add_live_chat(&mut app, "out-of-usage");
        let reply = Reply {
            chats: vec![Chat {
                session: limited_session,
                provider: Provider::Claude,
                conversation: None,
                title: None,
                fact: Fact {
                    kind: FAILED.into(),
                    words: "failed".into(),
                    unfinished: true,
                    at_ms: Some(1),
                    detail: None,
                    restarted_at_ms: None,
                    pull_request: None,
                },
            }],
            ..Reply::default()
        };
        drop(app.update(Message::NotificationUi(
            super::super::notification_ui::Action::Unfinished(reply),
        )));
        app.sidebar_state.set_card_activity(
            limited,
            crate::agent::Activity::new(Provider::Claude, ActivityState::Idle),
        );
        app.sidebar_state.set_card_limited(limited, true);

        let attention = app.sidebar_state.card_attention(limited);
        assert_eq!(attention.unread, 0);
        assert_eq!(attention.failure(), None);
        assert_eq!(attention.limited, 1);
        assert!(attention.needs_attention());

        let to_look_at = app.agents_to_look_at();
        assert_eq!(to_look_at.limited, [limited]);
        assert_eq!(to_look_at.stop_count(), 1);

        drop(app.focus_workspace_card(idle));
        drop(app.update(Message::RunCommand(NextDecision)));
        assert_eq!(app.workspace.focused(), Some(limited));
        assert!(app.notices.is_empty());

        // A read daemon usage wait that continues by itself is skipped, so it
        // does not sit ahead of unread chats for hours. Its unread news is
        // looked at as any other chat's, and clears when read.
        let (usage_wait, _, usage_wait_session) = add_live_chat(&mut app, "usage-wait");
        app.limit_waits_told(vec![LimitWaitView {
            chat: usage_wait_session,
            state: LimitWaitState::Waiting,
            until_ms: None,
            back: false,
            own: false,
            account: None,
        }]);
        let wait_attention = app.sidebar_state.card_attention(usage_wait);
        assert_eq!(wait_attention.unread, 0);
        assert_eq!(
            wait_attention.state(),
            Some(crate::sidebar::AttentionState::UsageWait)
        );
        assert!(!wait_attention.needs_attention());
        assert_eq!(app.agents_to_look_at().limited, [limited]);
        assert_eq!(app.agents_to_look_at().stop_count(), 1);

        // So is one whose provider still reports the limit.
        let (pane_wait, _, pane_wait_session) = add_live_chat(&mut app, "pane-wait");
        app.sidebar_state.set_card_activity(
            pane_wait,
            crate::agent::Activity::new(Provider::Claude, ActivityState::Idle),
        );
        app.sidebar_state.set_card_limited(pane_wait, true);
        let wait_as = |app: &mut Cagents, state| {
            app.limit_wait_told(
                pane_wait_session,
                Some(LimitWaitView {
                    chat: pane_wait_session,
                    state,
                    until_ms: None,
                    back: false,
                    own: true,
                    account: None,
                }),
            );
        };
        wait_as(&mut app, LimitWaitState::Waiting);
        assert_eq!(app.agents_to_look_at().limited, [limited]);
        // Turned off and on again while it waits, its mark follows.
        wait_as(&mut app, LimitWaitState::Ended);
        assert_eq!(app.agents_to_look_at().limited, [limited, pane_wait]);
        assert!(
            app.sidebar_state
                .card_attention(pane_wait)
                .needs_attention()
        );
        wait_as(&mut app, LimitWaitState::Waiting);
        assert!(
            !app.sidebar_state
                .card_attention(pane_wait)
                .needs_attention()
        );
        assert_eq!(app.agents_to_look_at().limited, [limited]);
        assert_eq!(app.agents_to_look_at().stop_count(), 1);

        // An unread daemon-waiting chat is visited until read.
        app.sidebar_state.observe_card_update(usage_wait);
        assert_eq!(app.agents_to_look_at().limited, [limited]);
        assert_eq!(app.agents_to_look_at().unread, [usage_wait]);
        drop(app.focus_workspace_card(idle));
        assert_eq!(walk(&mut app, Way::Next), limited);
        assert_eq!(walk(&mut app, Way::Next), usage_wait);
        assert_eq!(app.agents_to_look_at().stop_count(), 1);

        // A read chat whose limit wait ended or is unsure needs the person to
        // act, so it stays in the walk.
        let (ended, _, ended_session) = add_live_chat(&mut app, "limit-ended");
        app.sidebar_state.set_card_activity(
            ended,
            crate::agent::Activity::new(Provider::Claude, ActivityState::Idle),
        );
        app.sidebar_state.set_card_limited(ended, true);
        app.limit_wait_told(
            ended_session,
            Some(LimitWaitView {
                chat: ended_session,
                state: LimitWaitState::Ended,
                until_ms: None,
                back: false,
                own: true,
                account: None,
            }),
        );
        let (unsure, _, unsure_session) = add_live_chat(&mut app, "limit-unsure");
        app.sidebar_state.set_card_activity(
            unsure,
            crate::agent::Activity::new(Provider::Claude, ActivityState::Idle),
        );
        app.sidebar_state.set_card_limited(unsure, true);
        app.limit_wait_told(
            unsure_session,
            Some(LimitWaitView {
                chat: unsure_session,
                state: LimitWaitState::Unsure,
                until_ms: None,
                back: false,
                own: true,
                account: None,
            }),
        );
        assert_eq!(app.agents_to_look_at().limited, [limited, ended, unsure]);
    }

    /// An interrupted run whose outcome is unknown ranks ahead of routine
    /// finished unread chats, and is still visited without an unread entry.
    #[test]
    fn an_unknown_outcome_chat_ranks_ahead_of_routine_unread() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let titles = ["routine-unread", "outcome-unknown", "idle"];
        let [routine_unread, outcome_unknown, idle] =
            titles.map(|title| add_live_chat(&mut app, title).0);
        for card in [routine_unread, outcome_unknown] {
            app.sidebar_state.observe_card_update(card);
        }
        app.sidebar_state.set_update_concerns(BTreeMap::from([(
            outcome_unknown,
            crate::sidebar::UpdateConcern::Unconfirmed,
        )]));

        assert!(
            app.sidebar_state
                .card_attention(outcome_unknown)
                .needs_attention()
        );
        assert!(
            !app.sidebar_state
                .card_attention(routine_unread)
                .needs_attention()
        );
        let to_look_at = app.agents_to_look_at();
        assert_eq!(to_look_at.unconfirmed, [outcome_unknown]);
        assert_eq!(to_look_at.unread, [routine_unread]);
        assert_eq!(to_look_at.stop_count(), 2);

        // Even though routine_unread sits first in sidebar order, the unknown
        // outcome is visited first and cleared on read before moving on.
        drop(app.focus_workspace_card(idle));
        assert_eq!(walk(&mut app, Way::Next), outcome_unknown);
        assert!(!app.sidebar_state.has_card_update(outcome_unknown));
        assert_eq!(walk(&mut app, Way::Next), routine_unread);
        assert!(!app.sidebar_state.has_card_update(routine_unread));
        assert!(app.notices.is_empty());
        assert_eq!(walk(&mut app, Way::Next), routine_unread);
        assert!(app.notices.recent().any(|logged| {
            logged.notice.message
                == "No agent is waiting, failed or out of usage, has an unknown outcome or is unread"
        }));

        // An unconfirmed stop with no unread entry is still visited.
        let unconfirmed_only = CardId::new();
        let direct = ToLookAt {
            unconfirmed: vec![unconfirmed_only],
            ..ToLookAt::default()
        };
        assert_eq!(direct.stop_count(), 1);
        let stops = direct.stops(&[unconfirmed_only]);
        assert_eq!(stops.len(), 1);
        assert_eq!(stops[0].need, Need::Unconfirmed);
        assert_eq!(stops[0].step.cards(), [unconfirmed_only].as_slice());
    }

    /// Priority ordering visits Waiting, Refresh, Failed, Limited,
    /// Unconfirmed, then Unread, deduplicating multi-flag and mirrored cards.
    #[test]
    fn priority_orders_waiting_failed_limited_unconfirmed_then_unread_without_duplicates() {
        use crate::chat::unfinished::{Chat, FAILED, Fact, Reply};
        let mut app = super::super::tests::context_inspector_test_app(false);
        let titles = ["unread", "unconfirmed", "limited", "failed", "asks", "idle"];
        let chats = titles.map(|title| add_live_chat(&mut app, title));
        let failed_session = chats[3].2;
        let [unread, unconfirmed, limited, failed, asks, idle] = chats.map(|(card, ..)| card);
        // Place a mirrored pane of `limited` first in sidebar order with only
        // an unread flag, while `limited` itself carries both `limited` and
        // `unconfirmed`: the conversation must appear once as `Limited`.
        let (limited_mirror, _) = add_mirrored_chat(&mut app, limited);
        Arc::make_mut(&mut app.durable).cards.arrange_within(&[
            limited_mirror,
            unread,
            unconfirmed,
            limited,
            failed,
            asks,
            idle,
        ]);

        ask(&mut app, asks);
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
                    restarted_at_ms: None,
                    pull_request: None,
                },
            }],
            ..Reply::default()
        };
        drop(app.update(Message::NotificationUi(
            super::super::notification_ui::Action::Unfinished(reply),
        )));
        app.sidebar_state.set_card_activity(
            limited,
            crate::agent::Activity::new(Provider::Claude, ActivityState::Idle),
        );
        app.sidebar_state.set_card_limited(limited, true);
        for card in [limited_mirror, unread, unconfirmed, limited] {
            app.sidebar_state.observe_card_update(card);
        }
        app.sidebar_state.set_update_concerns(BTreeMap::from([
            (unconfirmed, crate::sidebar::UpdateConcern::Unconfirmed),
            (limited, crate::sidebar::UpdateConcern::Unconfirmed),
        ]));

        let limited_attention = app.sidebar_state.card_attention(limited);
        assert_eq!(
            (limited_attention.limited, limited_attention.unconfirmed),
            (1, 1)
        );
        let to_look_at = app.agents_to_look_at();
        assert_eq!(to_look_at.limited, [limited]);
        assert_eq!(to_look_at.unconfirmed, [unconfirmed]);
        assert_eq!(to_look_at.unread, [unread]);
        assert_eq!(to_look_at.stop_count(), 5);

        drop(app.focus_workspace_card(idle));
        for expected in [asks, failed, limited, unconfirmed, unread, asks] {
            assert_eq!(walk(&mut app, Way::Next), expected);
        }
        // Unconfirmed and unread were read during the forward walk; waiting,
        // failed, and limited stay reachable going backwards.
        assert_eq!(app.agents_to_look_at().stop_count(), 3);
        for expected in [limited, failed, asks] {
            assert_eq!(walk(&mut app, Way::Previous), expected);
        }

        // Direct stop ordering across all six needs with overlapping cards.
        let cards = [0; 6].map(|_| CardId::new());
        let direct = ToLookAt {
            queue: DecisionQueue {
                entries: vec![DecisionEntry {
                    session: TerminalId::new(),
                    card: cards[4],
                    cards: vec![cards[4]],
                    activity: ActivityState::Approval,
                    request_count: 0,
                    status: DecisionStatus::NeedsRefresh,
                }],
                asking: vec![cards[5]],
                failed: vec![cards[3], cards[5]],
            },
            limited: vec![cards[2], cards[3]],
            unconfirmed: vec![cards[1], cards[2]],
            unread: vec![cards[0], cards[1], cards[2], cards[4]],
        };
        let stops = direct.stops(&cards);
        let needs_and_cards: Vec<_> = stops
            .iter()
            .map(|stop| (stop.need, stop.step.cards()[0]))
            .collect();
        assert_eq!(
            needs_and_cards,
            [
                (Need::Waiting, cards[5]),
                (Need::Refresh, cards[4]),
                (Need::Failed, cards[3]),
                (Need::Limited, cards[2]),
                (Need::Unconfirmed, cards[1]),
                (Need::Unread, cards[0]),
            ]
        );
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
        // and the request leaves the runtime immediately.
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

    /// A daemon that is replaced takes its chats' connections with it for a
    /// moment. A decision goes on waiting through it, and needs a look only
    /// once the chat isn't back.
    #[test]
    fn a_decision_waits_on_while_its_daemon_is_replaced() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (card, target, _) = add_live_chat(&mut app, "asking");
        drop(app.focus_workspace_card(card));
        let approval = sample_request(RequestKind::Approval, "appr", "Allow Bash", "Run build");
        publish_requests(&mut app, card, vec![approval]);
        let handle = app.chat_runtime(target).unwrap().handle().cloned().unwrap();
        handle.disconnect_for_test();
        drop(app.update(Message::ChatUi(ChatAction::Wake(
            target,
            crate::chat::client::Wake::Disconnected("fixture: replaced".into()),
        ))));
        let decisions = app.sidebar_state.decisions();
        assert_eq!((decisions.pending, decisions.needs_refresh), (1, 0));
        app.chat_loss_shows_for_test(card);
        let decisions = app.sidebar_state.decisions();
        assert_eq!((decisions.pending, decisions.needs_refresh), (0, 1));
    }

    #[test]
    fn disconnect_retains_needs_refresh_until_the_chat_reconnects() {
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
        app.decision_inbox.note_disconnected(session, pending);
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

        // Reconnect with empty requests clears NeedsRefresh.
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
        app.sync_decision_inbox_summary();
        assert_eq!(app.sidebar_state.decisions().pending, 0);
        assert_eq!(app.sidebar_state.decisions().needs_refresh, 0);
    }

    /// Going to a decision leaves no control behind that leads back. What the
    /// person was in is still the pane or channel they used last: Ctrl+Tab
    /// returns to it within a channel, and Alt+Tab from another one, with a
    /// further press for every channel come through since.
    #[test]
    fn ctrl_tab_and_alt_tab_return_from_the_decisions_to_where_the_person_was() {
        use crate::app::tests::KeyPress;
        use crate::workspace_widget::GlobalShortcut::NextDecision;
        use keyboard::Modifiers;
        use keyboard::key::Named;
        let mut app = super::super::tests::context_inspector_test_app(false);
        let titles = ["beside", "origin", "asks here", "asks there", "asks too"];
        let [beside, origin, here, there, too] = titles.map(|title| add_live_chat(&mut app, title));
        let [home, ..] = file_in_channels(
            &mut app,
            [
                ("Home", vec![beside.0, origin.0, here.0]),
                ("There", vec![there.0]),
                ("Too", vec![too.0]),
            ],
        );
        drop(app.navigate_to_channel(home));
        drop(app.update(Message::FocusCard(origin.0)));
        app.capture_workspace_history();

        let ask = |app: &mut Cagents, card| {
            let request = sample_request(RequestKind::Approval, "r", "Allow", "cmd");
            publish_requests(app, card, vec![request]);
        };
        ask(&mut app, here.0);
        drop(app.update(Message::RunCommand(NextDecision)));
        assert_eq!(app.workspace.focused(), Some(here.0));
        let tab = KeyPress::named(Named::Tab).modifiers(Modifiers::CTRL);
        drop(app.update(tab.message(false)));
        drop(app.update(Message::KeyEvent {
            event: keyboard::Event::ModifiersChanged(Modifiers::empty()),
            captured: false,
        }));
        assert_eq!(app.workspace.focused(), Some(origin.0));

        publish_requests(&mut app, here.0, Vec::new());
        drop(app.mark_cards_read(vec![here.0]));
        ask(&mut app, there.0);
        ask(&mut app, too.0);
        for hops in 1..=2 {
            for _ in 0..hops {
                drop(app.open_next_decision());
                assert_ne!(app.durable.active_channel, Some(home));
                app.capture_workspace_history();
            }
            for _ in 0..hops {
                app.cycle_right();
            }
            drop(app.commit_workspace_preview());
            assert_eq!(app.durable.active_channel, Some(home), "after {hops}");
            assert_eq!(app.workspace.focused(), Some(origin.0));
        }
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
    }
}
