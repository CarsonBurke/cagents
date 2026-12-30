//! One daemon broker: provider callbacks only coalesce bounded semantic records.
//! The broker alone touches SQLite and the desktop's notification service,
//! outside HostState. Linux delivers through the freedesktop portal; macOS,
//! where the daemon has no app bundle to post from, through `osascript`.
mod batching;
pub(super) mod device_notices;
mod journal;
pub(super) mod mobile_relay;
pub(super) mod orphaned;
#[cfg(target_os = "macos")]
mod osascript;
pub(super) mod phone_watch;
#[cfg(target_os = "linux")]
mod portal;
pub(super) mod presenters;
mod push_wake;
mod review_monitor;
mod withdrawals;
use journal::Journal;
#[cfg(target_os = "macos")]
use osascript::{
    Activation, PortalOwner, Poster as DesktopBackend, connect, remove, send, send_test,
};
#[cfg(target_os = "linux")]
use portal::{Activation, Portal as DesktopBackend, PortalOwner, connect, remove, send, send_test};
use review_monitor::ReviewMonitor;
use withdrawals::Withdrawals;

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError, mpsc};
use uuid::Uuid;

use super::state::{ClientId, HostLock, SharedHost};
use crate::{
    model::{BootId, RunId, TerminalId, agent_recovery::AgentProcessIdentity},
    notifications::{Event, Kind, Notice, Preferences, Presence, Snapshot, Target, TestOutcome},
};

const MAX_PENDING: usize = 2048;
const MAX_REVIEW_UPDATES: usize = 16;
// One stable portal ID and one legacy journal ID per retained notice.
const MAX_WITHDRAWALS: usize = MAX_PENDING * 2;
const MAX_ACTIONS: usize = 32;
const MAX_ACTIVATION_TOKEN: usize = 4096;
const RETRY_DELAY: Duration = Duration::from_secs(30);

/// One notice as the desktop is given it.
struct Toast {
    /// What it replaces, and what withdraws it.
    id: Uuid,
    /// What a click sends back. macOS's helper brings none.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    opens: Uuid,
    message: crate::notifications::presentation::Message,
}

impl Toast {
    /// Content reaching this point has already passed broker privacy policy.
    fn of(notice: &Notice) -> Self {
        let id = batching::desktop_id(&notice.event.target);
        Self {
            id,
            opens: if matches!(notice.event.target, Target::Automation { .. }) {
                notice.id
            } else {
                id
            },
            message: crate::notifications::presentation::message(&notice.event, true),
        }
    }
}

#[derive(Default)]
struct InboxAttention {
    pending: BTreeSet<crate::agent_execution::Lineage>,
    events: BTreeMap<Target, Event>,
}

pub(in crate::host) type CommitAcknowledgement = std::sync::mpsc::Receiver<Result<(), String>>;

/// An in-flight commit is unacknowledged until the journal transaction
/// returns. Early shutdown or unwinding must explicitly fail the waiter.
struct CommitReceipt {
    reply: Option<std::sync::mpsc::Sender<Result<(), String>>>,
    resolved: bool,
    admission: journal::Admission,
}

struct RetainedTurn {
    session: TerminalId,
    actor: Uuid,
    generation: u64,
    through: u64,
    predecessors: BTreeSet<TerminalId>,
    before_retirement: bool,
    /// Called once the journal has the turn, unless it had it already.
    started: Box<dyn FnOnce() + Send>,
    receipt: CommitReceipt,
    _slot: OwnedSemaphorePermit,
}

impl CommitReceipt {
    fn new(reply: std::sync::mpsc::Sender<Result<(), String>>) -> Self {
        Self::admitted(reply, journal::Admission::default())
    }

    fn admitted(
        reply: std::sync::mpsc::Sender<Result<(), String>>,
        admission: journal::Admission,
    ) -> Self {
        Self {
            reply: Some(reply),
            resolved: false,
            admission,
        }
    }

    fn finish(mut self, result: Result<(), String>) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(result);
        }
    }
}

impl Drop for CommitReceipt {
    fn drop(&mut self) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(Err(
                "Notification journal did not commit; outcome remains unacknowledged".into(),
            ));
        }
    }
}

enum ReviewUpdate {
    Monitor(crate::notifications::review::MonitorUpdate),
    Observed(VecDeque<(Event, Option<crate::notifications::review::ScanPoint>)>),
}

struct QueuedReviewUpdate {
    update: ReviewUpdate,
    received_at: i64,
    // Admission includes updates detached by the broker and deferred on a
    // journal failure. Moving the item between queues keeps its slot.
    _slot: OwnedSemaphorePermit,
}

const TERMINAL_WAIT_PREFIX: &str = "terminal-wait:";

/// Evidence key prefix for daemon-memory sandbox approval waiting notices.
pub(in crate::host) const SANDBOX_WAIT_PREFIX: &str = "sandbox:";

/// A request an agent saved for the person to decide, as to schedule work. It
/// waits whatever its conversation does meanwhile, until it is decided.
const SAVED_REQUEST_PREFIX: &str = "saved-request:";

#[cfg(test)]
fn saved_request_key(id: Uuid) -> String {
    crate::notifications::Evidence::saved_request(id).key
}

fn saved_request_evidence(id: Uuid) -> crate::notifications::Evidence {
    crate::notifications::Evidence::saved_request(id)
}

fn is_saved_request(event: &Event) -> bool {
    event.evidence.is_saved_request()
}

/// The request `event` tells of, where it tells of a saved one.
fn saved_request(event: &Event) -> Option<Uuid> {
    let id = event.evidence.key.strip_prefix(SAVED_REQUEST_PREFIX)?;
    id.parse().ok()
}

/// Whether the unread notice of `unread` stays when `later` arrives for the same
/// conversation: a failure does as [`Kind::outlasts`] says, and so does a saved
/// request, which its agent finishing leaves undecided. The person was told of
/// the request once, and isn't told again at the end of each turn.
fn outlasts(unread: &Event, later: &Event) -> bool {
    matches!(later.target, Target::Session(_))
        && (unread.evidence.kind.outlasts(later.evidence.kind)
            || unread.evidence.kind == Kind::Waiting
                && unread.evidence.is_saved_request()
                && later.evidence.kind == Kind::Succeeded)
}

fn terminal_wait_prefix(boot: &BootId, process: AgentProcessIdentity) -> String {
    format!(
        "{TERMINAL_WAIT_PREFIX}{boot}:{}:{}:",
        process.pid, process.start
    )
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct WaitingClear {
    target: Target,
    source_prefix: Option<String>,
}

impl WaitingClear {
    fn native(target: Target) -> Self {
        Self {
            target,
            source_prefix: None,
        }
    }

    fn matches(&self, event: &Event) -> bool {
        event.evidence.kind == Kind::Waiting
            && event.target == self.target
            && match &self.source_prefix {
                Some(prefix) => event.evidence.key.starts_with(prefix),
                // Its agent working on decides no saved request.
                None => !event.evidence.is_saved_request(),
            }
    }
}

#[derive(Default)]
struct Pending {
    events: BTreeMap<Target, Event>,
    committed_events: VecDeque<(Event, CommitReceipt)>,
    inboxes: Option<InboxAttention>,
    retired: BTreeSet<Target>,
    // Provider lifecycle settlements coalesce by exact target. Keep them
    // through a journal outage even after the process that sent one has ended.
    cleared_waiting: BTreeSet<WaitingClear>,
    acknowledged: BTreeSet<Uuid>,
    predecessor_reads: BTreeMap<TerminalId, i64>,
    review_updates: VecDeque<QueuedReviewUpdate>,
    started_turns: BTreeSet<TerminalId>,
    retained_turns: VecDeque<RetainedTurn>,
    presence_changed: bool,
    actions: VecDeque<(Uuid, Option<String>)>,
    /// The portal service's latest owner, when it changed; `Some(None)` means
    /// it exited. A different owner has forgotten this daemon's registration.
    portal_owner: Option<PortalOwner>,
    reload: bool,
    preferences: Option<Preferences>,
    /// Requesters waiting on a test notification, each answered once.
    tests: Vec<std::sync::mpsc::Sender<TestOutcome>>,
    stopped: bool,
}

impl Pending {
    fn supersede(&mut self, sessions: &BTreeSet<TerminalId>) {
        // Another turn decides no saved request.
        self.events.retain(|target, event| {
            !matches!(target, Target::Session(id) if sessions.contains(id))
                || is_saved_request(event)
        });
        for (event, receipt) in &mut self.committed_events {
            if matches!(event.target, Target::Session(id) if sessions.contains(&id)) {
                receipt.admission.superseded = true;
            }
        }
    }

    fn start_turns(&mut self, sessions: BTreeSet<TerminalId>) {
        self.supersede(&sessions);
        // A confirmed provider boundary has no caller to retry it. Keep
        // one settlement per session through a journal outage.
        self.started_turns.extend(sessions);
    }

    fn flush_started_turns(
        &mut self,
        journal: &mut Journal,
    ) -> Result<Vec<(String, String)>, String> {
        if self.started_turns.is_empty() {
            return Ok(Vec::new());
        }
        let rows = journal.acknowledge_sessions(&self.started_turns)?;
        self.started_turns.clear();
        Ok(rows)
    }

    fn mark_retained_predecessors_of_retirement(&mut self, target: &Target) {
        if let Target::Session(session) = *target {
            for turn in self
                .retained_turns
                .iter_mut()
                .filter(|turn| turn.session == session)
            {
                turn.before_retirement = true;
            }
        }
    }

    fn flush_retained_turns(
        &mut self,
        journal: &mut Journal,
        before_retirement: bool,
        mut withdraw: impl FnMut(Vec<(String, String)>),
    ) -> Result<(), String> {
        while let Some(index) = self
            .retained_turns
            .iter()
            .position(|turn| turn.before_retirement == before_retirement)
        {
            let turn = &self.retained_turns[index];
            let rows = journal.acknowledge_retained_turn(
                turn.session,
                turn.actor,
                turn.generation,
                turn.through,
                &turn.predecessors,
            )?;
            let turn = self
                .retained_turns
                .remove(index)
                .expect("checked retained turn");
            if let Some(rows) = rows {
                self.supersede(&turn.predecessors);
                (turn.started)();
                withdraw(rows);
            }
            turn.receipt.finish(Ok(()));
        }
        Ok(())
    }

    fn commit_next_retirement(&mut self, journal: &mut Journal) -> Result<Option<Target>, String> {
        let Some(target) = self.retired.first() else {
            return Ok(None);
        };
        journal.retire(target.clone())?;
        Ok(self.retired.pop_first())
    }

    /// Mark one read notice in the journal; it stays queued if that fails.
    fn commit_acknowledgement(&mut self, journal: &mut Journal, id: Uuid) -> Result<(), String> {
        journal.acknowledge(id)?;
        self.acknowledged.remove(&id);
        Ok(())
    }

    /// This batch's work with `newer`, a later batch, applied after it, as if
    /// both had been queued as one: a later retirement withdraws an earlier
    /// event for its session, and a later event replaces an earlier one, unless
    /// the earlier one [`outlasts`] it.
    fn followed_by(mut self, newer: Pending) -> Pending {
        for target in newer.retired {
            let key = target.storage_key();
            self.events.retain(|queued, _| queued.storage_key() != key);
            self.committed_events
                .retain(|(event, _)| event.target().storage_key() != key);
            if matches!(target, Target::Session(_)) || self.retired.len() < MAX_PENDING {
                self.mark_retained_predecessors_of_retirement(&target);
                self.retired.insert(target);
            }
        }
        for clear in newer.cleared_waiting {
            self.clear_waiting(clear);
        }
        self.start_turns(newer.started_turns);
        for event in newer.events.into_values() {
            self.queue_event(event);
        }
        for id in newer.acknowledged {
            if self.acknowledged.len() < MAX_PENDING {
                self.acknowledged.insert(id);
            }
        }
        self.read_predecessors(newer.predecessor_reads);
        self.review_updates.extend(newer.review_updates);
        self.committed_events.extend(newer.committed_events);
        self.retained_turns.extend(newer.retained_turns);
        if newer.inboxes.is_some() {
            self.inboxes = newer.inboxes;
        }
        self.presence_changed |= newer.presence_changed;
        self.actions.extend(newer.actions);
        if newer.portal_owner.is_some() {
            self.portal_owner = newer.portal_owner;
        }
        if newer.reload {
            self.reload = true;
            self.preferences = newer.preferences;
        }
        self.tests.extend(newer.tests);
        self.stopped |= newer.stopped;
        self
    }

    fn queue_event(&mut self, event: Event) {
        let target = event.target();
        let key = target.storage_key();
        let queued = self
            .events
            .iter()
            .find(|(queued, _)| queued.storage_key() == key)
            .map(|(_, queued)| queued);
        if queued.is_some_and(|queued| outlasts(queued, &event)) {
            return;
        }
        let replaces_existing = queued.is_some();
        // Native callbacks have already fenced the exact session owner but
        // cannot replay a dropped outcome. Coalesce each session across a
        // journal outage rather than truncating it at the generic queue limit.
        if matches!(target, Target::Session(_))
            || self.events.len() < MAX_PENDING
            || replaces_existing
        {
            if replaces_existing {
                self.events.retain(|queued, _| queued.storage_key() != key);
            }
            self.events.insert(target, event);
        }
    }

    /// The next event to record. A retained request goes before a sandbox
    /// approval of its conversation, which would otherwise lose the
    /// conversation's one notice to it and never be announced again.
    fn next_event(&mut self) -> Option<(Event, Option<CommitReceipt>)> {
        if let Some((event, receipt)) = self.committed_events.pop_front() {
            return Some((event, Some(receipt)));
        }
        self.events.pop_first().map(|(_, event)| (event, None))
    }

    fn clear_waiting(&mut self, clear: WaitingClear) {
        if self
            .events
            .get(&clear.target)
            .is_some_and(|event| clear.matches(event))
        {
            self.events.remove(&clear.target);
        }
        for (event, receipt) in &mut self.committed_events {
            if clear.matches(event) {
                receipt.resolved = true;
            }
        }
        self.cleared_waiting.insert(clear);
    }

    fn read_predecessors(&mut self, reads: impl IntoIterator<Item = (TerminalId, i64)>) {
        for (session, through) in reads {
            self.predecessor_reads
                .entry(session)
                .and_modify(|current| *current = (*current).max(through))
                .or_insert(through);
        }
    }

    /// Apply the courier's latest inbox snapshot. That snapshot is complete,
    /// so it retires inbox attention only when its mail is gone; offline
    /// recipients keep theirs. New mail is recorded either way; without the
    /// journal's notices the retirements stay queued.
    fn reconcile_inboxes(&mut self, journal: &mut Journal) -> Result<(), String> {
        let Some(mut inboxes) = self.inboxes.take() else {
            return Ok(());
        };
        self.events.append(&mut inboxes.events);
        let notices = match journal.list() {
            Ok(notices) => notices,
            Err(error) => {
                self.inboxes = Some(inboxes);
                return Err(error);
            }
        };
        for notice in notices {
            if let Target::SessionInbox(lineage) = notice.event.target
                && !inboxes.pending.contains(&lineage)
            {
                self.retired.insert(Target::SessionInbox(lineage));
            }
        }
        Ok(())
    }

    /// The work that waits for an unavailable journal rather than being lost:
    /// attention, retirements, acknowledgements and the settings and windows
    /// they are judged by. Retained turn receipts stay with their fence.
    /// Other receipts and tests are answered at once, and a
    /// click on a notice is not replayed long after the person made it.
    fn deferred(self) -> Pending {
        Pending {
            events: self.events,
            inboxes: self.inboxes,
            retired: self.retired,
            cleared_waiting: self.cleared_waiting,
            acknowledged: self.acknowledged,
            predecessor_reads: self.predecessor_reads,
            review_updates: self.review_updates,
            started_turns: self.started_turns,
            retained_turns: self.retained_turns,
            presence_changed: self.presence_changed,
            reload: self.reload,
            preferences: self.preferences,
            ..Pending::default()
        }
    }
}

fn take_pending(core: &Shared) -> Pending {
    let mut queue = core.pending.lock().unwrap_or_else(|p| p.into_inner());
    let pending = std::mem::take(&mut *queue);
    // Stop admission remains closed while the broker drains this final batch.
    queue.stopped = pending.stopped;
    pending
}

struct Shared {
    pending: Mutex<Pending>,
    review_slots: Arc<Semaphore>,
    retained_turn_slots: Arc<Semaphore>,
    presence: Mutex<BTreeMap<ClientId, Presence>>,
    snapshot: Mutex<Snapshot>,
    presenters: Mutex<presenters::Presenters>,
    device_notices: Mutex<device_notices::DeviceNotices>,
    restored: std::sync::atomic::AtomicBool,
    wake: mpsc::Sender<()>,
}

#[derive(Clone)]
pub(super) struct Handle(Arc<Shared>);

impl Handle {
    pub(super) fn observe_review_monitor(
        &self,
        update: crate::notifications::review::MonitorUpdate,
    ) -> Result<(), String> {
        use crate::notifications::review::MonitorUpdate;
        match update {
            MonitorUpdate::Observations(observed) => {
                self.enqueue_review_update(ReviewUpdate::Observed(
                    observed
                        .events()
                        .map(|(event, point)| (event, Some(point)))
                        .collect(),
                ))
            }
            update => self.enqueue_review_update(ReviewUpdate::Monitor(update)),
        }
    }

    pub(super) fn observe_review_requests(
        &self,
        observed: crate::notifications::review::ObservedRequests,
    ) -> Result<(), String> {
        self.enqueue_review_update(ReviewUpdate::Observed(
            observed.events().map(|event| (event, None)).collect(),
        ))
    }

    fn enqueue_review_update(&self, update: ReviewUpdate) -> Result<(), String> {
        let mut pending = self.0.pending.lock().unwrap_or_else(|p| p.into_inner());
        if pending.stopped || self.0.wake.is_closed() {
            return Err("Review reconciliation is unavailable".into());
        }
        let slot =
            self.0
                .review_slots
                .clone()
                .try_acquire_owned()
                .map_err(|error| match error {
                    TryAcquireError::Closed => "Review reconciliation is unavailable".to_owned(),
                    TryAcquireError::NoPermits => "Review reconciliation is busy".to_owned(),
                })?;
        pending.review_updates.push_back(QueuedReviewUpdate {
            update,
            received_at: review_clock(),
            _slot: slot,
        });
        drop(pending);
        let _ = self.0.wake.try_send(());
        Ok(())
    }

    pub(super) fn session_started_turn(
        &self,
        session: TerminalId,
        mut predecessors: BTreeSet<TerminalId>,
    ) {
        predecessors.insert(session);
        self.change(|pending| pending.start_turns(predecessors));
    }

    /// The receipt confirms the commit, not that the disk has it: that comes
    /// with the next event's, if not before.
    pub(super) fn commit_retained_turn(
        &self,
        session: TerminalId,
        actor: Uuid,
        generation: u64,
        through: u64,
        predecessors: BTreeSet<TerminalId>,
        started: impl FnOnce() + Send + 'static,
    ) -> Result<CommitAcknowledgement, String> {
        let (reply, result) = std::sync::mpsc::channel();
        let mut pending = self.0.pending.lock().unwrap_or_else(|p| p.into_inner());
        if pending.stopped {
            return Err("Notification journal cannot admit a retained turn".into());
        }
        let slot = self
            .0
            .retained_turn_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| "Notification journal cannot admit a retained turn")?;
        pending.retained_turns.push_back(RetainedTurn {
            session,
            actor,
            generation,
            through,
            predecessors,
            before_retirement: false,
            started: Box::new(started),
            receipt: CommitReceipt::new(reply),
            _slot: slot,
        });
        drop(pending);
        let _ = self.0.wake.try_send(());
        Ok(result)
    }
    /// Real bounded enqueue state without a broker, portal, or worker thread.
    #[cfg(test)]
    pub(in crate::host) fn inert_for_test() -> (Self, impl Fn() -> Vec<Event>) {
        let (wake, receiver) = mpsc::channel(1);
        let shared = Arc::new(Shared {
            pending: Mutex::default(),
            review_slots: Arc::new(Semaphore::new(MAX_REVIEW_UPDATES)),
            retained_turn_slots: Arc::new(Semaphore::new(MAX_PENDING)),
            presence: Mutex::default(),
            snapshot: Mutex::default(),
            presenters: Mutex::default(),
            device_notices: Mutex::default(),
            restored: std::sync::atomic::AtomicBool::new(true),
            wake,
        });
        let observed = shared.clone();
        (Self(shared), move || {
            // Held so the queue stays open, as while a broker reads it.
            let _open = &receiver;
            observed
                .pending
                .lock()
                .unwrap()
                .events
                .values()
                .cloned()
                .collect()
        })
    }

    fn change(&self, change: impl FnOnce(&mut Pending)) {
        let mut pending = self.0.pending.lock().unwrap_or_else(|p| p.into_inner());
        if pending.stopped {
            return;
        }
        change(&mut pending);
        drop(pending);
        let _ = self.0.wake.try_send(());
    }

    pub(in crate::host) fn reconcile_automation_attention(&self) {
        self.change(|_| {});
    }

    pub fn record(&self, event: Event) {
        if event.validate().is_err() {
            return;
        }
        self.change(|pending| {
            // Producers fence worker identity before enqueueing. A newer
            // worker may reuse this session while retirement is still queued;
            // apply that retirement first, then its new event in the broker.
            pending.queue_event(event);
        });
    }

    /// Receipt confirms that the journal has the event on the disk, never merely
    /// enqueueing. Callers wait outside HostState and keep helper outbox entries
    /// on error.
    pub(in crate::host) fn record_committed(
        &self,
        event: Event,
    ) -> Result<std::sync::mpsc::Receiver<Result<(), String>>, String> {
        self.record_committed_admitted(event, journal::Admission::default(), false)
    }

    pub(in crate::host) fn record_retained(
        &self,
        event: Event,
        actor: Uuid,
        sequence: u64,
        resolved: bool,
    ) -> Result<CommitAcknowledgement, String> {
        self.record_committed_admitted(
            event,
            journal::Admission {
                retained: Some((actor, sequence)),
                ..journal::Admission::default()
            },
            resolved,
        )
    }

    fn record_committed_admitted(
        &self,
        event: Event,
        admission: journal::Admission,
        resolved: bool,
    ) -> Result<CommitAcknowledgement, String> {
        event.validate()?;
        let (receipt, result) = std::sync::mpsc::channel();
        let mut pending = self.0.pending.lock().unwrap_or_else(|p| p.into_inner());
        if pending.stopped || self.0.wake.is_closed() {
            return Err("Notification journal is stopping; outcome remains unacknowledged".into());
        }
        if pending.committed_events.len() >= MAX_PENDING {
            return Err("Notification commit queue is full; outcome remains unacknowledged".into());
        }
        if resolved {
            // Only this request's own notice: a sandbox approval may still
            // wait in the same conversation.
            pending.clear_waiting(WaitingClear {
                target: event.target(),
                source_prefix: Some(event.evidence.key.clone()),
            });
        }
        let mut receipt = CommitReceipt::admitted(receipt, admission);
        receipt.resolved = resolved;
        pending.committed_events.push_back((event, receipt));
        drop(pending);
        let _ = self.0.wake.try_send(());
        Ok(result)
    }

    pub(in crate::host) fn reconcile_inboxes(
        &self,
        pending_lineages: BTreeSet<crate::agent_execution::Lineage>,
        events: Vec<Event>,
    ) {
        let events = events
            .into_iter()
            .filter(|event| {
                matches!(event.target, Target::SessionInbox(_)) && event.validate().is_ok()
            })
            .take(MAX_PENDING)
            .map(|event| (event.target(), event))
            .collect();
        self.change(|pending| {
            pending.inboxes = Some(InboxAttention {
                pending: pending_lineages,
                events,
            })
        });
    }

    pub fn clear_session_waiting(&self, session: TerminalId) {
        self.change(|pending| {
            pending.clear_waiting(WaitingClear::native(Target::Session(session)))
        });
    }

    fn settle_saved_request(&self, sessions: Vec<TerminalId>, id: Uuid) {
        self.change(|pending| {
            for session in sessions {
                pending.clear_waiting(WaitingClear {
                    target: Target::Session(session),
                    source_prefix: Some(crate::notifications::Evidence::saved_request(id).key),
                });
            }
        });
    }

    pub(super) fn record_terminal_wait(
        &self,
        mut event: Event,
        boot: &BootId,
        process: AgentProcessIdentity,
    ) {
        event.evidence.key = terminal_wait_prefix(boot, process) + &event.evidence.key;
        self.record(event);
    }

    pub(super) fn clear_terminal_waiting(
        &self,
        session: TerminalId,
        boot: &BootId,
        process: AgentProcessIdentity,
    ) {
        self.change(|pending| {
            pending.clear_waiting(WaitingClear {
                target: Target::Session(session),
                source_prefix: Some(terminal_wait_prefix(boot, process)),
            });
        });
    }

    pub(super) fn terminal_waits(
        &self,
        boot: &BootId,
        sessions: &[TerminalId],
    ) -> Result<BTreeMap<TerminalId, AgentProcessIdentity>, String> {
        let boot_prefix = format!("{TERMINAL_WAIT_PREFIX}{boot}:");
        let process = |event: &Event| {
            if event.evidence.kind != Kind::Waiting {
                return None;
            }
            let key = event.evidence.key.strip_prefix(&boot_prefix)?;
            let (pid, key) = key.split_once(':')?;
            let (start, _) = key.split_once(':')?;
            Some(AgentProcessIdentity {
                pid: pid.parse().ok()?,
                start: start.parse().ok()?,
            })
        };
        let mut waits = BTreeMap::new();
        let missing = {
            let snapshot = self.0.snapshot.lock().unwrap_or_else(|p| p.into_inner());
            let mut visible = BTreeSet::new();
            for notice in &snapshot.notices {
                if let Target::Session(session) = notice.event.target {
                    visible.insert(session);
                    if !notice.acknowledged
                        && let Some(process) = process(&notice.event)
                    {
                        waits.insert(session, process);
                    }
                }
            }
            if snapshot.notices.len() < journal::MAX_SESSIONS as usize {
                return Ok(waits);
            }
            sessions
                .iter()
                .copied()
                .filter(|id| !visible.contains(id))
                .collect::<Vec<_>>()
        };
        if !missing.is_empty()
            && let Some(path) = journal_path()
        {
            Journal::open_reader(&path)?.visit_unread_sessions(&missing, |session, event| {
                if let Some(process) = process(&event) {
                    waits.insert(session, process);
                }
            })?;
        }
        Ok(waits)
    }

    pub fn retire(&self, session: TerminalId) {
        self.retire_target(Target::Session(session));
    }

    pub fn retire_target(&self, target: Target) {
        let storage_key = target.storage_key();
        self.change(|pending| {
            pending
                .events
                .retain(|queued, _| queued.storage_key() != storage_key);
            pending
                .committed_events
                .retain(|(event, _)| event.target().storage_key() != storage_key);
            pending.mark_retained_predecessors_of_retirement(&target);
            if matches!(target, Target::Session(_)) || pending.retired.len() < MAX_PENDING {
                pending.retired.insert(target);
            }
        });
    }

    pub fn presence(&self, client: ClientId, presence: Option<Presence>) {
        let mut current = self.0.presence.lock().unwrap_or_else(|p| p.into_inner());
        // Windows republish unchanged presence; the broker already has it.
        if current.get(&client) == presence.as_ref() {
            return;
        }
        if let Some(presence) = presence {
            current.insert(client, presence);
        } else {
            current.remove(&client);
        }
        drop(current);
        self.change(|pending| {
            pending.presence_changed = true;
        });
    }

    /// `client`'s window offers the desktop of the computer it is on, or
    /// withdraws the offer; see [`presenters`]. Returns the notices that
    /// belong there now, or `None` until the journal is read: until then an
    /// empty list wouldn't mean that nothing does.
    pub(in crate::host) fn present(
        &self,
        client: ClientId,
        offered: presenters::Offered,
    ) -> Option<Vec<Notice>> {
        if !self.is_restored() {
            return None;
        }
        let snapshot = self.snapshot();
        let (notices, changed) = self
            .0
            .presenters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .offer(client, offered, &snapshot, Instant::now());
        if changed {
            self.change(|_| {});
        }
        Some(notices)
    }

    /// Someone pressed something in `window`, one of this computer's own,
    /// `ago`.
    pub(in crate::host) fn window_used(&self, window: &str, ago: Duration) {
        let now = Instant::now();
        let windows = self
            .0
            .presence
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let changed = self
            .0
            .presenters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .use_here(&windows, window, now.checked_sub(ago).unwrap_or(now), now);
        if changed {
            self.change(|_| {});
        }
    }

    /// Whose windows are in use; see [`presenters::Presenters::attended`].
    pub(in crate::host) fn attended(&self) -> Option<crate::notifications::Side> {
        self.0
            .presenters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .attended(Instant::now())
    }

    /// Shows a device's notices on this desktop in place of any `client`
    /// already shows; see [`device_notices`]. The receiver yields once the
    /// desktop took them, and disconnects if the broker stops first.
    pub(in crate::host) fn show_device_notices(
        &self,
        client: ClientId,
        claim: device_notices::Claim,
        posted: &[Uuid],
    ) -> std::sync::mpsc::Receiver<device_notices::Outcome> {
        let answer = self
            .0
            .device_notices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .claim(client, claim, posted);
        self.change(|_| {});
        answer
    }

    /// `client` closed: its window shows this computer's notices no more, and
    /// the notices of a device it worked with leave this desktop.
    pub(in crate::host) fn forget(&self, client: ClientId) {
        let offered = self
            .0
            .presenters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .forget(client, Instant::now());
        let claimed = self
            .0
            .device_notices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .forget(client);
        if offered || claimed {
            self.change(|_| {});
        }
    }

    pub fn acknowledge(&self, id: Uuid) {
        self.change(|pending| {
            if pending.acknowledged.len() < MAX_PENDING {
                pending.acknowledged.insert(id);
            }
        });
    }

    pub fn reload(&self, preferences: Option<Preferences>) {
        self.change(|pending| {
            pending.reload = true;
            pending.preferences = preferences;
        });
    }

    /// Queues a test notification. The receiver yields its outcome once the
    /// broker has tried it, and disconnects if the broker stops first.
    pub fn test(&self) -> std::sync::mpsc::Receiver<TestOutcome> {
        let (sender, receiver) = std::sync::mpsc::channel();
        self.change(|pending| {
            if pending.tests.len() < MAX_PENDING {
                pending.tests.push(sender);
            }
        });
        receiver
    }

    pub(in crate::host) fn unread_automation_notices(&self) -> Vec<(Uuid, Uuid, u64)> {
        self.0
            .snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .notices
            .iter()
            .filter_map(|notice| match notice.event.target {
                Target::Automation { id, sequence } if !notice.acknowledged => {
                    Some((notice.id, id, sequence))
                }
                _ => None,
            })
            .collect()
    }

    /// The unread notices of automations' runs that failed or were interrupted.
    pub(in crate::host) fn unread_run_failures(&self) -> Vec<(Uuid, crate::model::RunId)> {
        self.0
            .snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .notices
            .iter()
            .filter_map(|notice| match notice.event.target {
                Target::AgentRun(run)
                    if !notice.acknowledged
                        && matches!(
                            notice.event.evidence.kind,
                            Kind::Failed | Kind::Interrupted
                        ) =>
                {
                    Some((notice.id, run))
                }
                _ => None,
            })
            .collect()
    }

    pub(in crate::host) fn purge_queued_merged_worktrees(&self) {
        self.change(|pending| {
            pending
                .events
                .retain(|target, _| !matches!(target, Target::MergedWorktree(_)));
        });
    }

    pub(in crate::host) fn is_restored(&self) -> bool {
        self.0.restored.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(in crate::host) fn merged_worktree_targets(&self) -> Vec<Target> {
        let (targets, overflowed) = {
            let snapshot = self.0.snapshot.lock().unwrap_or_else(|p| p.into_inner());
            let targets = snapshot
                .notices
                .iter()
                .filter(|notice| matches!(notice.event.target, Target::MergedWorktree(_)))
                .map(|notice| notice.event.target.clone())
                .collect::<Vec<_>>();
            (
                targets,
                snapshot.notices.len() >= journal::MAX_SESSIONS as usize,
            )
        };
        if overflowed
            && let Some(path) = journal_path()
            && let Ok(mut reader) = Journal::open_reader(&path)
            && let Ok(all) = reader.merged_worktree_targets()
        {
            return all;
        }
        targets
    }

    pub fn snapshot(&self) -> Snapshot {
        self.0
            .snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

/// Tells of the request the agent of `session` just saved for the person to
/// decide, and may be waiting for. The notice opens that conversation, which
/// offers the request.
pub(super) fn saved_request_waits(host: &SharedHost, session: TerminalId) {
    saved_requests_changed(host, &[session]);
    if let Some(notifications) = host.services().notifications()
        && let Some(asker) = super::agent_execution::live_session(host, session)
        && let Some(provider) = asker.provider
        && let Some((id, asks)) = undecided_request(host, session)
    {
        let mut event = Event::session(
            session,
            provider,
            asker.directory,
            saved_request_evidence(id),
        );
        // The broker names the conversation.
        event.content = Some(crate::notifications::Content {
            conversation: String::new(),
            preview: crate::notifications::presentation::plain_preview(&asks),
            request: Some(crate::notifications::RequestType::Approval),
        });
        notifications.record(event);
    }
}

/// Has everything that says what agents are doing look again at `sessions`,
/// whose conversation just saved a request or had one decided.
fn saved_requests_changed(host: &SharedHost, sessions: &[TerminalId]) {
    host.watchers().mobile_sessions_changed();
    host.tally_updates().notify_one();
    if let Some(work) = host.services().work() {
        work.standings_changed(sessions);
    }
}

/// Settles what tells of the saved request `id` of the conversation `asker`,
/// which was decided.
pub(super) fn settle_saved_request(
    host: &SharedHost,
    asker: crate::agent_execution::Lineage,
    id: Uuid,
) {
    let sessions = super::agent_execution::registry(host).and_then(|registry| {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .lineage_succession(asker)
    });
    match sessions {
        Ok(sessions) => {
            saved_requests_changed(host, &sessions);
            if let Some(notifications) = host.services().notifications() {
                notifications.settle_saved_request(sessions, id);
            }
        }
        Err(error) => tracing::warn!(%error, "cannot settle the notice of a decided request"),
    }
}

fn undecided_request(host: &SharedHost, session: TerminalId) -> Option<(Uuid, String)> {
    super::agent_execution::registry(host)
        .and_then(|registry| {
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .undecided_request(session)
        })
        .unwrap_or_else(|error| {
            tracing::warn!(%session, %error, "cannot read what a notified session asked for");
            None
        })
}

/// Tells of each recent request that still waits to be decided. The last daemon
/// may have ended between saving one and its notice. Those the `journal` had a
/// notice of, whichever session of the conversation it was for, are left out.
fn tell_of_saved_requests(host: &SharedHost, journal: &Journal) {
    let since = super::agent_execution::now().saturating_sub(journal::NEWS.as_millis() as u64);
    let sessions = super::agent_execution::registry(host).and_then(|registry| {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let mut sessions = Vec::new();
        for asker in registry.undecided_askers(since)? {
            let succession = registry.lineage_succession(asker)?;
            let Some(session) = succession.first().copied() else {
                continue;
            };
            let Some((request, _)) = registry.undecided_request(session)? else {
                continue;
            };
            if !journal.has_told(&succession, &saved_request_evidence(request))? {
                sessions.push(session);
            }
        }
        Ok(sessions)
    });
    match sessions {
        Ok(sessions) => {
            for session in sessions {
                saved_request_waits(host, session);
            }
        }
        Err(error) => tracing::warn!(%error, "cannot read which saved requests wait"),
    }
}

/// Capture the exact predecessor set and committed notice boundary at
/// authenticated read acceptance. The broker can page through that set while
/// leaving any newer replacement unread.
pub(super) fn acknowledge_predecessors(host: &SharedHost, session: TerminalId) {
    let notifications = host.services().notifications();
    let registry = host.services().execution_registry();
    let (Some(notifications), Some(registry), Some(path)) =
        (notifications, registry, journal_path())
    else {
        return;
    };
    let predecessors = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .notice_predecessors(session);
    let reads = predecessors.and_then(|predecessors| {
        if predecessors.is_empty() {
            return Ok(None);
        }
        let through = Journal::open_reader(&path)?
            .latest_ordinal()
            .map_err(|error| error.to_string())?;
        Ok(Some((predecessors, through)))
    });
    match reads {
        Ok(Some((predecessors, through))) => notifications.change(|pending| {
            pending.read_predecessors(predecessors.into_iter().map(|session| (session, through)));
        }),
        Ok(_) => {}
        Err(error) => {
            tracing::debug!(%session, %error, "could not capture committed predecessor attention")
        }
    }
}

fn apply_predecessor_reads(
    journal: &mut Journal,
    reads: &mut BTreeMap<TerminalId, i64>,
    delivery: &mut BTreeMap<Target, Notice>,
    mut cleared: impl FnMut(Uuid, TerminalId),
) -> Result<(), String> {
    let mut pending = std::mem::take(reads).into_iter();
    let mut first_error = None;
    loop {
        let page: BTreeMap<_, _> = pending.by_ref().take(journal::QUERY_BATCH).collect();
        if page.is_empty() {
            return first_error.map_or(Ok(()), Err);
        }
        if let Err(error) = apply_predecessor_read_page(journal, &page, delivery, &mut cleared) {
            // A failed page must not prevent other exact notices from being
            // acknowledged or suppressed before desktop delivery resumes.
            reads.extend(page);
            first_error.get_or_insert(error);
        }
    }
}

fn apply_predecessor_read_page(
    journal: &mut Journal,
    page: &BTreeMap<TerminalId, i64>,
    delivery: &mut BTreeMap<Target, Notice>,
    mut cleared: impl FnMut(Uuid, TerminalId),
) -> Result<(), String> {
    let exact = journal.unread_predecessor_ids(page)?;
    // The person already read these exact notices. A failed disk write
    // must not allow a waiting desktop delivery to announce them again.
    delivery.retain(|_, notice| !exact.contains_key(&notice.id));
    journal.acknowledge_predecessor_ids(&exact)?;
    for (id, session) in exact {
        cleared(id, session);
    }
    Ok(())
}

pub(super) fn predecessor_sessions(
    host: &SharedHost,
    session: TerminalId,
) -> Result<BTreeSet<TerminalId>, String> {
    let registry = super::agent_execution::registry(host)?;
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    registry.notice_predecessors(session)
}

pub(super) struct Broker {
    handle: Handle,
    mobile_relay: Option<mobile_relay::Worker>,
    _push_wake: Option<push_wake::Worker>,
    thread: Option<JoinHandle<()>>,
}

impl Broker {
    pub fn start(
        host: &SharedHost,
        application: crate::notifications::Application,
    ) -> std::io::Result<Self> {
        let (wake, receiver) = mpsc::channel(1);
        let handle = Handle(Arc::new(Shared {
            pending: Mutex::default(),
            review_slots: Arc::new(Semaphore::new(MAX_REVIEW_UPDATES)),
            retained_turn_slots: Arc::new(Semaphore::new(MAX_PENDING)),
            presence: Mutex::default(),
            snapshot: Mutex::default(),
            presenters: Mutex::default(),
            device_notices: Mutex::default(),
            restored: std::sync::atomic::AtomicBool::new(false),
            wake,
        }));
        let shared = Arc::downgrade(&handle.0);
        let phone_watch = Arc::clone(host.phone_watch());
        let host = Arc::downgrade(host);
        let path = journal_path();
        let broker_path = path.clone();
        let thread = thread::Builder::new()
            .name("cagentsd-notifications".into())
            .spawn(move || {
                supervise(&shared, &host, || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|error| error.to_string())?;
                    runtime.block_on(run(
                        shared.clone(),
                        host.clone(),
                        receiver,
                        application,
                        broker_path,
                        preferences,
                        connect,
                    ));
                    Ok(())
                });
            })?;
        let push_wake = match (
            crate::mobile::notify::settings_path(),
            crate::mobile::push::enrolments_path(),
            crate::mobile::push::vapid_path(),
            path.clone(),
        ) {
            (Some(settings), Some(enrolments), Some(vapid), Some(journal)) => {
                crate::mobile::pairing::AuthorizedKeys::of_user()
                    .and_then(|keys| {
                        push_wake::Worker::start(
                            push_wake::Paths {
                                settings,
                                enrolments,
                                vapid,
                                journal,
                            },
                            keys,
                            phone_watch,
                        )
                    })
                    .map_err(|_| tracing::warn!("Phone push wake worker unavailable"))
                    .ok()
            }
            _ => None,
        };
        let mobile_relay = match (crate::mobile::notify::settings_path(), path) {
            (Some(settings), Some(journal)) => crate::mobile::pairing::AuthorizedKeys::of_user()
                .and_then(|keys| mobile_relay::Worker::start(settings, journal, keys))
                .map_err(|_| tracing::warn!("Mobile notification worker unavailable"))
                .ok(),
            _ => None,
        };
        Ok(Self {
            handle,
            mobile_relay,
            _push_wake: push_wake,
            thread: Some(thread),
        })
    }

    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }

    pub(super) fn mobile_relay(&self) -> Option<mobile_relay::Handle> {
        self.mobile_relay.as_ref().map(mobile_relay::Worker::handle)
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.handle.change(|pending| pending.stopped = true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn supervise(
    shared: &Weak<Shared>,
    host: &Weak<HostLock>,
    run: impl FnOnce() -> Result<(), String>,
) {
    if let Err(error) = super::service::attempt("notification service", run) {
        tracing::warn!(%error, "desktop notifications are unavailable");
        let Some(core) = shared.upgrade() else {
            return;
        };
        let pending = std::mem::replace(
            &mut *core.pending.lock().unwrap_or_else(|p| p.into_inner()),
            Pending {
                stopped: true,
                ..Default::default()
            },
        );
        answer_tests(&pending.tests, &TestOutcome::Unavailable(error.clone()));
        // Attention already collected by the broker remains readable even if
        // its portal/runtime fails. Only the delivery capability is lost.
        let mut snapshot = core
            .snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        snapshot.diagnostic = Some(format!("Notifications unavailable: {error}"));
        publish(shared, host, snapshot);
    }
}

/// Explicit notification reads see the current journal, even while the
/// broker awaits desktop delivery. Text remains subject to the broker's
/// published privacy projection.
pub(super) fn committed_snapshot(mut published: Snapshot) -> Snapshot {
    let Some(dirs) = crate::instance::project_dirs() else {
        return published;
    };
    match Journal::committed_notices(&dirs.data_dir().join(FILE_NAME)) {
        Ok(notices) => combine_committed_notices(&mut published, notices),
        Err(error) => {
            tracing::debug!(%error, "could not read the committed attention journal");
        }
    }
    published
}

fn combine_committed_notices(published: &mut Snapshot, mut notices: Vec<Notice>) {
    let previews = published
        .notices
        .drain(..)
        .filter_map(|notice| notice.event.content.map(|preview| (notice.id, preview)))
        .collect::<std::collections::HashMap<_, _>>();
    for notice in &mut notices {
        if let Some(content) = notice.event.content.take() {
            notice.event.content = previews
                .get(&notice.id)
                .cloned()
                .or_else(|| content.unquoted());
        }
    }
    published.notices = notices;
}

fn publish(shared: &Weak<Shared>, host: &Weak<HostLock>, snapshot: Snapshot) {
    if let Some(shared) = shared.upgrade() {
        let mut current = shared.snapshot.lock().unwrap_or_else(|p| p.into_inner());
        if *current == snapshot {
            return;
        }
        let automation_waiting = snapshot.notices.iter().any(|notice| {
            !notice.acknowledged && matches!(notice.event.target, Target::Automation { .. })
        });
        let terminal_waiting = snapshot
            .notices
            .iter()
            .chain(&current.notices)
            .any(|notice| {
                !notice.acknowledged
                    && notice.event.evidence.kind == Kind::Waiting
                    && notice.event.evidence.key.starts_with(TERMINAL_WAIT_PREFIX)
            });
        *current = snapshot;
        drop(current);
        if let Some(host) = host.upgrade() {
            host.watchers().notifications_changed();
            if terminal_waiting {
                host.agent_activity_wake().notify();
            }
            if automation_waiting {
                super::automations::wake(&host);
            }
        }
    }
}

fn read_settings_toml() -> Result<Option<toml::Value>, String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let Some(path) = crate::instance::settings_path() else {
        return Ok(None);
    };
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(format!("Cannot read notification settings: {error}")),
    };
    if !file
        .metadata()
        .map_err(|error| error.to_string())?
        .is_file()
    {
        return Err("Notification settings are not a regular file".into());
    }
    let mut text = String::new();
    file.take(1024 * 1024 + 1)
        .read_to_string(&mut text)
        .map_err(|error| error.to_string())?;
    if text.len() > 1024 * 1024 {
        return Err("Notification settings exceed one MiB".into());
    }
    toml::from_str(&text)
        .map(Some)
        .map_err(|error| format!("Invalid notification settings: {error}"))
}

fn preferences() -> Result<Preferences, String> {
    let Some(value) = read_settings_toml()? else {
        return Ok(Preferences::default());
    };
    value.get("notifications").cloned().map_or_else(
        || Ok(Preferences::default()),
        |value| {
            value
                .try_into()
                .map_err(|error| format!("Invalid notification settings: {error}"))
        },
    )
}

/// Reads `send_problems_back` from `settings.toml`.
pub(super) fn send_problems_back() -> Result<bool, String> {
    crate::instance::settings_path()
        .map_or(Ok(true), |path| crate::settings::send_problems_back(&path))
}

/// Reads `notify_merged_worktrees` from `settings.toml`, honoring the legacy
/// `auto_delete_merged_worktrees` key until the file is rewritten.
pub(super) fn notify_merged_worktrees() -> Result<bool, String> {
    let Some(value) = read_settings_toml()? else {
        return Ok(false);
    };
    let field = value
        .get("notify_merged_worktrees")
        .or_else(|| value.get("auto_delete_merged_worktrees"));
    match field {
        None => Ok(false),
        Some(toml::Value::Boolean(enabled)) => Ok(*enabled),
        Some(_) => Err("Invalid notify_merged_worktrees setting".into()),
    }
}

impl Shared {
    /// Queue one desktop activation of a notice for the broker loop.
    ///
    /// A click can arrive both as an application action and as a portal signal
    /// on backends that emit both. Deliveries that meet in the queue coalesce
    /// into one activation that keeps whichever carried an activation token;
    /// activation is idempotent, so a delivery after the drain is harmless.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    fn activate(&self, id: Uuid, token: Option<String>) {
        let token = token.filter(|token| token.len() <= MAX_ACTIVATION_TOKEN);
        let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((_, queued)) = pending.actions.iter_mut().find(|(queued, _)| *queued == id) {
            if queued.is_none() {
                *queued = token;
            }
        } else if pending.actions.len() < MAX_ACTIONS {
            pending.actions.push_back((id, token));
        }
        drop(pending);
        let _ = self.wake.try_send(());
    }
}

fn queue_withdrawal(queue: &mut Withdrawals, id: Uuid) {
    queue.legacy(id);
}

fn withdraw_sessions(
    withdrawals: &mut Withdrawals,
    delivery: &mut BTreeMap<Target, Notice>,
    rows: Vec<(String, String)>,
) {
    for (session, id) in rows {
        if let (Ok(session), Ok(id)) = (session.parse(), id.parse()) {
            let target = Target::Session(session);
            delivery.remove(&target);
            withdraw_target(withdrawals, id, &target);
        }
    }
}

fn withdraw_notice(queue: &mut Withdrawals, notice: &Notice) {
    withdraw_target(queue, notice.id, &notice.event.target);
}

fn withdraw_target(queue: &mut Withdrawals, id: Uuid, target: &Target) {
    queue.group(batching::desktop_id(target));
    // A predecessor used the journal UUID as its portal ID. Retire that toast
    // too; removing an absent ID is harmless and preserves upgrade privacy.
    queue_withdrawal(queue, id);
}

/// Reads a journal that just opened into `snapshot`, without the content of
/// earlier notices when previews are off.
fn restore(
    journal: &mut Journal,
    policy: &Preferences,
    snapshot: &mut Snapshot,
    withdrawals: &mut Withdrawals,
) -> Result<(), String> {
    if !policy.message_previews
        && let Err(error) = journal.clear_content()
    {
        snapshot.diagnostic = Some(error);
    }
    match journal.list() {
        Ok(notices) => snapshot.notices = notices,
        Err(error) => snapshot.diagnostic = Some(error),
    }
    for notice in &snapshot.notices {
        if notice.acknowledged {
            withdraw_notice(withdrawals, notice);
        }
    }
    if !policy.message_previews {
        revoke_previews(snapshot, withdrawals);
    }
    reserve_withdrawals(journal, snapshot, withdrawals).map(|_| ())
}

/// Takes off the desktop what `policy` no longer lets it show. It stays in the
/// journal: preferences never manufacture an acknowledgement.
fn retract_refused(
    policy: &Preferences,
    snapshot: &Snapshot,
    withdrawals: &mut Withdrawals,
    focused: impl Fn(&Event) -> bool,
) {
    for notice in &snapshot.notices {
        if !policy.allows(notice.event.evidence.kind, focused(&notice.event)) {
            withdraw_notice(withdrawals, notice);
        }
    }
}

/// What the last daemon recorded and put on no desktop, which this one tells of
/// once the windows had the time to come back: until then it can't know who is
/// looking at what, nor what no longer waits.
#[derive(Default)]
enum CatchUp {
    /// The journal has yet to open.
    #[default]
    Unread,
    Due(Instant, BTreeSet<Uuid>),
    Done,
}

impl CatchUp {
    /// Reads what the last daemon left, the first time the journal opens.
    fn read(
        &mut self,
        journal: &Journal,
        shared: &Weak<Shared>,
        snapshot: &mut Snapshot,
        due: Instant,
    ) {
        if !matches!(self, Self::Unread) {
            return;
        }
        let untold = snapshot
            .notices
            .iter()
            .filter(|notice| {
                !notice.acknowledged && !notice.delivered && journal::is_news(notice.id)
            })
            .map(|notice| notice.id)
            .collect();
        *self = Self::Due(due, untold);
        match journal.device_toasts() {
            Ok(left) => {
                device_notices(shared, |devices| devices.left_behind(left, due));
            }
            Err(error) => snapshot.diagnostic = Some(error),
        }
    }

    fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Due(due, _) => Some(*due),
            Self::Unread | Self::Done => None,
        }
    }

    /// The notices to tell of, once, when they are due at `now`.
    fn take_due(&mut self, now: Instant) -> Option<BTreeSet<Uuid>> {
        let Self::Due(due, untold) = self else {
            return None;
        };
        if now < *due {
            return None;
        }
        let untold = std::mem::take(untold);
        *self = Self::Done;
        Some(untold)
    }
}

/// Queues the notices `untold` that nobody has seen since.
fn queue_untold(
    untold: &BTreeSet<Uuid>,
    snapshot: &Snapshot,
    delivery: &mut BTreeMap<Target, Notice>,
    schedule: &mut batching::Schedule,
    now: Instant,
) {
    for notice in &snapshot.notices {
        if untold.contains(&notice.id) && !notice.acknowledged && !notice.delivered {
            schedule.update(notice.event.target(), notice.event.evidence.kind, now);
            delivery.insert(notice.event.target(), notice.clone());
        }
    }
}

/// Drops the deliveries that aren't `wanted` any more. The next daemon isn't to
/// tell of them either, unless it was unreadable settings that refused them.
fn drop_unwanted(
    journal: &mut Journal,
    delivery: &mut BTreeMap<Target, Notice>,
    settings_known: bool,
    wanted: impl Fn(&Notice) -> bool,
) -> Result<(), String> {
    let mut dropped = Vec::new();
    delivery.retain(|_, notice| {
        let wanted = wanted(notice);
        if !wanted {
            dropped.push(notice.id);
        }
        wanted
    });
    if !settings_known {
        return Ok(());
    }
    let mut failure = None;
    for id in dropped {
        failure = journal.delivered(id).err().or(failure);
    }
    failure.map_or(Ok(()), Err)
}

fn review_clock() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
        .unwrap_or_default()
}

fn expire_review_notices(
    monitor: &mut ReviewMonitor,
    journal: &mut Journal,
    snapshot: &mut Snapshot,
    withdrawals: &mut Withdrawals,
) -> BTreeSet<Uuid> {
    match monitor.expire(journal, &snapshot.notices, Instant::now(), review_clock()) {
        Ok(ids) => acknowledge_review_notices(snapshot, withdrawals, ids, |id| {
            journal.acknowledge(id).map(|_| ())
        }),
        Err(error) => {
            snapshot.diagnostic = Some(error);
            BTreeSet::new()
        }
    }
}

fn acknowledge_review_notices(
    snapshot: &mut Snapshot,
    withdrawals: &mut Withdrawals,
    candidates: Vec<Uuid>,
    mut persist: impl FnMut(Uuid) -> Result<(), String>,
) -> BTreeSet<Uuid> {
    let candidates: BTreeSet<_> = candidates.into_iter().collect();
    let mut acknowledged = BTreeSet::new();
    for notice in &mut snapshot.notices {
        if candidates.contains(&notice.id) && !notice.acknowledged {
            match persist(notice.id) {
                Ok(()) => {
                    notice.acknowledged = true;
                    acknowledged.insert(notice.id);
                    withdraw_notice(withdrawals, notice);
                }
                Err(error) => snapshot.diagnostic = Some(error),
            }
        }
    }
    acknowledged
}

/// Desktop revocation must not depend on a successful SQLite rewrite. Preserve
/// exact attention IDs while removing rich context from the published snapshot.
fn revoke_previews(snapshot: &mut Snapshot, withdrawals: &mut Withdrawals) {
    withdrawals.protect(
        snapshot
            .notices
            .iter()
            .map(|notice| batching::desktop_id(&notice.event.target)),
    );
    for notice in &mut snapshot.notices {
        if notice.event.quotes() {
            notice.event.stop_quoting();
            withdraw_notice(withdrawals, notice);
        }
    }
}

fn reserve_withdrawals(
    journal: &mut Journal,
    snapshot: &Snapshot,
    withdrawals: &mut Withdrawals,
) -> Result<BTreeSet<Uuid>, String> {
    let current: Vec<_> = snapshot
        .notices
        .iter()
        .map(|notice| batching::desktop_id(&notice.event.target))
        .collect();
    withdrawals.protect(current.iter().copied());
    let durable = journal.group_withdrawals_for(&current)?;
    for id in &durable {
        withdrawals.group(*id);
    }
    Ok(durable)
}

fn action_notice(snapshot: &Snapshot, id: Uuid) -> Option<&Notice> {
    snapshot.notices.iter().find(|notice| {
        if matches!(notice.event.target, Target::Automation { .. }) {
            !notice.acknowledged && notice.id == id
        } else {
            notice.id == id || batching::desktop_id(&notice.event.target) == id
        }
    })
}

fn action_if_current<T>(
    notice: &Notice,
    resolved: impl FnOnce(Uuid, u64) -> Result<bool, String>,
    route: impl FnOnce() -> T,
) -> Result<Option<T>, String> {
    if let Target::Automation { id, sequence } = notice.event.target
        && resolved(id, sequence)?
    {
        return Ok(None);
    }
    Ok(Some(route()))
}

fn route_notification_action(
    host: &SharedHost,
    notice: &Notice,
) -> Result<Option<crate::notifications::Destination>, String> {
    let route = || {
        host.watchers().activate_notification_destination(
            notice.event.target(),
            notice.event.source_session(),
            notice.window.as_deref(),
            notice.event.destination.as_ref(),
        )
    };
    if !matches!(notice.event.target, Target::Automation { .. }) {
        return Ok(Some(route()));
    }
    let registry = super::agent_execution::registry(host)?;
    // Serialize exact action authorization and its nonblocking routing with
    // resume, edit, and removal. Launching or raising a window comes later.
    let registry = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    action_if_current(
        notice,
        |id, seq| registry.automation_attention_resolved(id, seq),
        route,
    )
}

fn discard_resolved_delivery(
    journal: &mut Journal,
    snapshot: &mut Snapshot,
    withdrawals: &mut Withdrawals,
    delivery: &mut BTreeMap<Target, Notice>,
    notice: &Notice,
) -> Result<(), String> {
    // The registry already proved this toast obsolete. Leaving it ready in
    // the delivery queue makes the broker retry a failed SQLite write without
    // waiting for the reconciliation deadline.
    delivery.remove(&notice.event.target());
    journal.acknowledge(notice.id)?;
    if let Some(current) = snapshot
        .notices
        .iter_mut()
        .find(|current| current.id == notice.id)
    {
        current.acknowledged = true;
    }
    withdraw_notice(withdrawals, notice);
    Ok(())
}

struct ReviewDelivery<'a> {
    pending: &'a mut BTreeMap<Target, Notice>,
    schedule: &'a mut batching::Schedule,
    presence: &'a BTreeMap<ClientId, Presence>,
    policy: &'a Preferences,
    handover: &'a presenters::Handover,
}

fn apply_review_updates(
    monitor: &mut ReviewMonitor,
    journal: &mut Journal,
    snapshot: &mut Snapshot,
    withdrawals: &mut Withdrawals,
    updates: &mut VecDeque<QueuedReviewUpdate>,
    delivery: ReviewDelivery<'_>,
) -> Result<(), String> {
    while let Some(queued) = updates.front_mut() {
        match &mut queued.update {
            ReviewUpdate::Observed(observed) => {
                while let Some((event, point)) = observed.front() {
                    let focused = delivery.handover.read(delivery.presence, event);
                    let suppressed = !delivery.handover.allows_new(
                        delivery.policy,
                        event.evidence.kind,
                        focused,
                    );
                    if let Some(notice) = ReviewMonitor::record(
                        journal,
                        event.clone(),
                        point.clone(),
                        suppressed,
                        queued.received_at,
                    )? {
                        if !suppressed {
                            delivery.schedule.update(
                                notice.event.target(),
                                notice.event.evidence.kind,
                                Instant::now(),
                            );
                            delivery
                                .pending
                                .insert(notice.event.target(), notice.clone());
                        }
                        // Later censuses in this FIFO see earlier committed observations.
                        snapshot.notices.push(notice);
                    }
                    // A partial page retries only its unfinished suffix.
                    observed.pop_front();
                }
            }
            ReviewUpdate::Monitor(update) => {
                let ids = monitor.apply(
                    update.clone(),
                    journal,
                    &snapshot.notices,
                    queued.received_at,
                )?;
                let cleared = acknowledge_review_notices(snapshot, withdrawals, ids, |_| Ok(()));
                if !cleared.is_empty() {
                    delivery
                        .pending
                        .retain(|_, notice| !cleared.contains(&notice.id));
                }
            }
        }
        updates.pop_front();
    }
    Ok(())
}

/// Defer a toast if an accepted census can retire that exact review request.
fn review_census_pending(updates: &VecDeque<QueuedReviewUpdate>, target: &Target) -> bool {
    use crate::notifications::review::MonitorUpdate;

    let Target::PullRequest(request) = target else {
        return false;
    };
    if updates.is_empty() {
        return false;
    }
    let repository = request.repository_key();
    updates.iter().any(|queued| match &queued.update {
        ReviewUpdate::Monitor(MonitorUpdate::Completed(census)) => {
            census.viewer == request.viewer
                && census.repository.same_repository(&repository)
                && census.current.get(&request.number) != Some(&request.request)
        }
        _ => false,
    })
}

fn shared_review_census_pending(shared: &Weak<Shared>, target: &Target) -> bool {
    matches!(target, Target::PullRequest(_))
        && shared.upgrade().is_some_and(|shared| {
            review_census_pending(
                &shared
                    .pending
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .review_updates,
                target,
            )
        })
}

/// When the next notice is due, none before its own `earliest`.
fn delivery_deadline(
    delivery: &BTreeMap<Target, Notice>,
    schedule: &batching::Schedule,
    review_updates: &VecDeque<QueuedReviewUpdate>,
    earliest: impl Fn(&Notice) -> Option<Instant>,
) -> Option<Instant> {
    delivery
        .iter()
        .filter(|(target, _)| !review_census_pending(review_updates, target))
        .filter_map(|(target, notice)| Some(schedule.due(target)?.max(earliest(notice)?)))
        .min()
}

fn delivery_batch(
    delivery: &BTreeMap<Target, Notice>,
    schedule: &batching::Schedule,
    withdrawals: &Withdrawals,
    review_updates: &VecDeque<QueuedReviewUpdate>,
    now: Instant,
    belongs: impl Fn(&Notice) -> bool,
) -> Vec<Notice> {
    delivery
        .values()
        .filter(|notice| belongs(notice))
        .filter(|notice| {
            schedule.ready(&notice.event.target(), now)
                && !withdrawals.contains(&batching::desktop_id(&notice.event.target))
                && !review_census_pending(review_updates, &notice.event.target)
        })
        .take(8)
        .cloned()
        .collect()
}

/// Reads or changes who shows this computer's notices, while the broker runs.
fn presenters<T>(
    shared: &Weak<Shared>,
    with: impl FnOnce(&mut presenters::Presenters) -> T,
) -> Option<T> {
    let shared = shared.upgrade()?;
    let mut presenters = shared.presenters.lock().unwrap_or_else(|p| p.into_inner());
    Some(with(&mut presenters))
}

/// Reads or changes the notices of devices this desktop shows, while the
/// broker runs.
fn device_notices<T>(
    shared: &Weak<Shared>,
    with: impl FnOnce(&mut device_notices::DeviceNotices) -> T,
) -> Option<T> {
    let shared = shared.upgrade()?;
    let mut devices = shared
        .device_notices
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    Some(with(&mut devices))
}

fn answer_tests(requesters: &[std::sync::mpsc::Sender<TestOutcome>], outcome: &TestOutcome) {
    for requester in requesters {
        // A requester that gave up waiting has nothing left to tell.
        let _ = requester.send(outcome.clone());
    }
}

fn commit_waiting_clears(
    journal: &mut Journal,
    cleared: &BTreeSet<WaitingClear>,
    mut committed: impl FnMut(&Target, Uuid),
) -> Result<(), String> {
    for clear in cleared {
        if let Some(id) =
            journal.acknowledge_waiting(&clear.target, |event| clear.matches(event))?
        {
            committed(&clear.target, id);
        }
    }
    Ok(())
}

/// Flush accepted attention settlement and ensuing outcomes on ordinary exit.
fn settle_attention_at_shutdown(
    shared: &Weak<Shared>,
    journal: &mut Journal,
    pending: &mut Pending,
) -> bool {
    if let Some(shared) = shared.upgrade() {
        let mut queued = shared
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !queued.stopped {
            return false;
        }
        let last = std::mem::take(&mut *queued);
        queued.stopped = true;
        drop(queued);
        *pending = std::mem::take(pending).followed_by(last);
    }
    if !pending.review_updates.is_empty()
        && let Err(error) = settle_review_updates_at_shutdown(journal, &mut pending.review_updates)
    {
        tracing::warn!(%error, "accepted review updates could not settle during shutdown");
    }
    if let Err(error) = commit_waiting_clears(journal, &pending.cleared_waiting, |_, _| {}) {
        tracing::warn!(%error, "could not record waiting attention settlement at shutdown");
        return true;
    }
    if !pending.predecessor_reads.is_empty()
        && let Err(error) = apply_predecessor_reads(
            journal,
            &mut pending.predecessor_reads,
            &mut BTreeMap::new(),
            |_, _| {},
        )
    {
        tracing::warn!(%error, "accepted conversation reads could not settle during shutdown");
    }
    for id in pending.acknowledged.clone() {
        if let Err(error) = pending.commit_acknowledgement(journal, id) {
            tracing::warn!(%error, "read notices could not settle during shutdown");
            // Each further write could wait for a locked journal as long.
            break;
        }
    }
    if let Err(error) = pending.flush_started_turns(journal) {
        tracing::warn!(%error, "confirmed turn attention could not settle during shutdown");
        return true;
    }
    if let Err(error) = pending.flush_retained_turns(journal, true, |_| {}) {
        tracing::warn!(%error, "retiring retained turn attention could not settle during shutdown");
        return true;
    }
    while !pending.retired.is_empty() {
        if let Err(error) = pending.commit_next_retirement(journal) {
            tracing::warn!(%error, "accepted notice retirement could not settle during shutdown");
            return true;
        }
    }
    if let Err(error) = pending.flush_retained_turns(journal, false, |_| {}) {
        tracing::warn!(%error, "retained turn attention could not settle during shutdown");
        return true;
    }
    // These accepted outcomes already follow the merged lifecycle boundaries.
    // Leave new unread entries in the journal without attempting a toast.
    for mut event in std::mem::take(&mut pending.events).into_values() {
        if matches!(event.target, Target::Session(_)) {
            event.stop_quoting();
            if let Err(error) = journal.record_admitted(
                event,
                true,
                journal::Admission {
                    withdraw_previous: true,
                    ..journal::Admission::default()
                },
            ) {
                tracing::warn!(%error, "accepted session attention could not settle during shutdown");
            }
        }
    }
    true
}

fn settle_review_updates_at_shutdown(
    journal: &mut Journal,
    updates: &mut VecDeque<QueuedReviewUpdate>,
) -> Result<(), String> {
    // The journal can have a committed prefix from a previous retry or from
    // another batch. Reconcile pending censuses against its current contents.
    let mut snapshot = Snapshot {
        notices: journal.list()?,
        ..Default::default()
    };
    apply_review_updates(
        &mut ReviewMonitor::default(),
        journal,
        &mut snapshot,
        &mut Withdrawals::default(),
        updates,
        ReviewDelivery {
            pending: &mut BTreeMap::new(),
            schedule: &mut batching::Schedule::default(),
            presence: &BTreeMap::new(),
            policy: &Preferences {
                enabled: false,
                ..Default::default()
            },
            handover: &presenters::Handover::default(),
        },
    )
}

fn session_settlement_admitted(shared: &Weak<Shared>, event: &Event) -> bool {
    let Target::Session(session) = event.target else {
        return false;
    };
    shared.upgrade().is_some_and(|shared| {
        let pending = shared.pending.lock().unwrap_or_else(|p| p.into_inner());
        pending.started_turns.contains(&session) && !is_saved_request(event)
            || pending
                .cleared_waiting
                .iter()
                .any(|clear| clear.matches(event))
    })
}

fn retained_turn_pending(shared: &Weak<Shared>, event: &Event) -> bool {
    let Target::Session(session) = event.target else {
        return false;
    };
    shared.upgrade().is_some_and(|shared| {
        let pending = shared.pending.lock().unwrap_or_else(|p| p.into_inner());
        pending
            .retained_turns
            .iter()
            .any(|turn| turn.session == session || turn.predecessors.contains(&session))
    })
}

async fn wait_for_work(receiver: &mut mpsc::Receiver<()>, retry: Option<Instant>) -> bool {
    if let Some(retry) = retry {
        tokio::select! {
            value = receiver.recv() => value.is_some(),
            _ = tokio::time::sleep_until(retry.into()) => true,
        }
    } else {
        receiver.recv().await.is_some()
    }
}

fn record_attention_committed_policy(
    journal: &mut Journal,
    mut event: Event,
    suppressed: bool,
    receipt: Option<CommitReceipt>,
    policy: &Preferences,
    resolved: bool,
) -> Result<Option<Notice>, String> {
    if !policy.message_previews {
        event.stop_quoting();
    }
    if !resolved {
        return record_attention_committed(journal, event, suppressed, receipt);
    }
    // The retained actor may discard its outbox entry as soon as it receives
    // this receipt. Persist replay evidence and the acknowledgement together.
    let mut admission = receipt
        .as_ref()
        .map_or_else(journal::Admission::default, |receipt| receipt.admission);
    admission.resolved_waiting = true;
    let result = journal.record_admitted(event, suppressed, admission);
    finish_attention_receipt(&result, receipt);
    result
}

/// Names the conversation an outcome is about as its tab does. The chat
/// itself knows only what its provider and first request call it. Where
/// notifications say nothing of a conversation, this adds nothing.
fn name_conversation(host: &Weak<HostLock>, event: &mut Event) {
    // One that did not come back is named with the ID that resumes it.
    if event.evidence.kind == Kind::NotResumed {
        return;
    }
    let (Target::Session(session), Some(content)) = (&event.target, &mut event.content) else {
        return;
    };
    let Some(host) = host.upgrade() else {
        return;
    };
    let title = host.chat_presentation().title(*session);
    let saved = super::agent_execution::registry(&host).and_then(|registry| {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .saved_names(*session)
    });
    match saved {
        Ok(saved) => {
            if let Some(name) = saved.name(title.as_deref()) {
                content.conversation = crate::notifications::presentation::title(&name);
            }
        }
        Err(error) => {
            tracing::warn!(%session, %error, "cannot read the saved names of a notified session");
        }
    }
}

fn record_broker_event(
    journal: &mut Journal,
    event: Event,
    suppressed: bool,
    receipt: Option<CommitReceipt>,
    policy: &Preferences,
    registry: impl FnOnce() -> Result<super::agent_execution::SharedRegistry, String>,
) -> Result<Option<Notice>, String> {
    let resolved = receipt.as_ref().is_some_and(|receipt| receipt.resolved);
    if let Target::Automation { id, sequence } = event.target {
        // Management uses this registry guard. The journal edge must be
        // admitted before that transaction resolves it, or skipped afterward.
        let recorded = registry().and_then(|registry| {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            if registry.automation_attention_resolved(id, sequence)? {
                return Ok(None);
            }
            protect_automation_toast(journal, id, &event.target, |previous| {
                registry.automation_attention_resolved(id, previous)
            })?;
            record_attention_committed_policy(journal, event, suppressed, None, policy, false)
        });
        if let Some(receipt) = receipt {
            receipt.finish(recorded.as_ref().map(|_| ()).map_err(Clone::clone));
        }
        return recorded;
    }
    record_attention_committed_policy(journal, event, suppressed, receipt, policy, resolved)
}

fn record_session_outcome(
    journal: &mut Journal,
    pending: &mut Pending,
    event: Event,
    suppressed: bool,
    policy: &Preferences,
) -> Result<Option<Notice>, String> {
    let result =
        record_attention_committed_policy(journal, event.clone(), suppressed, None, policy, false);
    if result.is_err() {
        pending.queue_event(event);
    }
    result
}

fn protect_automation_toast(
    journal: &mut Journal,
    id: Uuid,
    target: &Target,
    resolved: impl FnOnce(u64) -> Result<bool, String>,
) -> Result<(), String> {
    if let Some((previous, sequence)) = journal.automation_notice(id)?
        && resolved(sequence)?
    {
        // Commit the stable desktop cleanup before the new event can overwrite
        // the only journal row containing the old notice's sequence.
        journal.remember_notice_withdrawal(target, previous)?;
    }
    Ok(())
}

#[derive(Default)]
struct AutomationRetry(Option<(Instant, String)>);

impl AutomationRetry {
    fn deadline(&self) -> Option<Instant> {
        self.0.as_ref().map(|(due, _)| *due)
    }

    fn update(&mut self, result: Result<(), String>, snapshot: &mut Snapshot, now: Instant) {
        match result {
            Ok(()) => {
                if let Some((_, error)) = self.0.take()
                    && snapshot.diagnostic.as_deref() == Some(error.as_str())
                {
                    snapshot.diagnostic = None;
                }
            }
            Err(error) => {
                let due = self
                    .deadline()
                    .filter(|due| *due > now)
                    .unwrap_or(now + RETRY_DELAY);
                snapshot.diagnostic = Some(error.clone());
                self.0 = Some((due, error));
            }
        }
    }
}

fn restore_automation_attention(
    journal: &mut Journal,
    host: &Weak<HostLock>,
    snapshot: &mut Snapshot,
    withdrawals: &mut Withdrawals,
    reopening: bool,
    retry: &mut AutomationRetry,
) {
    let result = check_automation_attention(journal, host, snapshot, withdrawals, reopening);
    retry.update(result, snapshot, Instant::now());
}

fn check_automation_attention(
    journal: &mut Journal,
    host: &Weak<HostLock>,
    snapshot: &mut Snapshot,
    withdrawals: &mut Withdrawals,
    reopening: bool,
) -> Result<(), String> {
    if !snapshot.notices.iter().any(|notice| {
        matches!(notice.event.target, Target::Automation { .. })
            && (reopening || !notice.acknowledged)
            || tells_of_pause(notice).is_some()
            || !notice.acknowledged && is_saved_request(&notice.event)
    }) {
        return Ok(());
    }
    let Some(host) = host.upgrade() else {
        return Ok(());
    };
    let registry = super::agent_execution::registry(&host)?;
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let resolved = reconcile_automation_attention(
        journal,
        snapshot,
        withdrawals,
        reopening,
        |id, sequence| registry.automation_attention_resolved(id, sequence),
    );
    let restated = drop_past_pauses(journal, snapshot, withdrawals, |run| {
        registry.automation_pause_is_over(run)
    });
    let settled = settle_decided_requests(journal, snapshot, withdrawals, |request| {
        registry.awaits_decision(request)
    });
    resolved.and(restated).and(settled)
}

/// Settles the notice of each saved request that no longer `waits` to be
/// decided. [`settle_saved_request`] does so at once; a daemon that ended in
/// between left the notice unread.
fn settle_decided_requests(
    journal: &mut Journal,
    snapshot: &mut Snapshot,
    withdrawals: &mut Withdrawals,
    waits: impl Fn(Uuid) -> Result<bool, String>,
) -> Result<(), String> {
    let mut failure = None;
    for notice in &mut snapshot.notices {
        let Some(request) = saved_request(&notice.event).filter(|_| !notice.acknowledged) else {
            continue;
        };
        let decided = waits(request).and_then(|waits| {
            if !waits {
                journal.acknowledge(notice.id)?;
            }
            Ok(!waits)
        });
        match decided {
            Ok(true) => {
                notice.acknowledged = true;
                withdraw_notice(withdrawals, notice);
            }
            Ok(false) => {}
            Err(error) => failure = Some(error),
        }
    }
    failure.map_or(Ok(()), Err)
}

/// The run `notice` is about, where it also says that the run paused its
/// automation.
fn tells_of_pause(notice: &Notice) -> Option<RunId> {
    let Target::AgentRun(run) = notice.event.target else {
        return None;
    };
    let content = notice.event.content.as_ref()?;
    content
        .preview
        .starts_with(super::model::ITS_AUTOMATION_IS_PAUSED)
        .then_some(run)
}

/// Has the notice of a run that paused its automation tell only of the run once
/// the pause is `over`. Its toast can't be changed without alerting again, so
/// that goes, and the notice stays in the app until it is read.
fn drop_past_pauses(
    journal: &mut Journal,
    snapshot: &mut Snapshot,
    withdrawals: &mut Withdrawals,
    over: impl Fn(RunId) -> Result<bool, String>,
) -> Result<(), String> {
    let mut failure = None;
    for notice in &mut snapshot.notices {
        let Some(run) = tells_of_pause(notice) else {
            continue;
        };
        let restated = over(run).and_then(|over| {
            if !over {
                return Ok(None);
            }
            let mut restated = notice.clone();
            if let Some(content) = &mut restated.event.content {
                content.preview.clear();
            }
            journal.restate(&restated).map(|()| Some(restated))
        });
        match restated {
            Ok(Some(restated)) => {
                *notice = restated;
                if notice.delivered {
                    withdraw_notice(withdrawals, notice);
                }
            }
            Ok(None) => {}
            Err(error) => failure = Some(error),
        }
    }
    failure.map_or(Ok(()), Err)
}

fn reconcile_automation_attention(
    journal: &mut Journal,
    snapshot: &mut Snapshot,
    withdrawals: &mut Withdrawals,
    reopening: bool,
    resolved: impl Fn(uuid::Uuid, u64) -> Result<bool, String>,
) -> Result<(), String> {
    let mut failure = None;
    for notice in &mut snapshot.notices {
        let Target::Automation { id, sequence } = notice.event.target else {
            continue;
        };
        if notice.acknowledged && !reopening {
            continue;
        }
        match resolved(id, sequence) {
            Ok(true) => {
                if !notice.acknowledged {
                    match journal.acknowledge(notice.id) {
                        Ok(_) => notice.acknowledged = true,
                        Err(error) => {
                            failure = Some(error);
                            continue;
                        }
                    }
                }
                // A daemon can exit between acknowledging and removing the
                // toast. Retry the idempotent withdrawal when reopening.
                withdraw_notice(withdrawals, notice);
            }
            Ok(false) => {}
            Err(error) => failure = Some(error),
        }
    }
    failure.map_or(Ok(()), Err)
}

fn record_attention_committed(
    journal: &mut Journal,
    event: Event,
    suppressed: bool,
    receipt: Option<CommitReceipt>,
) -> Result<Option<crate::notifications::Notice>, String> {
    let result = match &receipt {
        Some(receipt) => journal.record_admitted(event, suppressed, receipt.admission),
        None => journal.record(event, suppressed),
    };
    finish_attention_receipt(&result, receipt);
    result
}

fn finish_attention_receipt(
    result: &Result<Option<Notice>, String>,
    receipt: Option<CommitReceipt>,
) {
    if let Some(receipt) = receipt {
        let committed = result.as_ref().map(|_| ()).map_err(Clone::clone);
        receipt.finish(committed);
    }
}

/// Drives the real bounded commit queue and journal without a portal or thread.
#[cfg(test)]
pub(in crate::host) struct JournalTestBridge {
    handle: Handle,
    _receiver: mpsc::Receiver<()>,
    journal: Journal,
}

#[cfg(test)]
impl JournalTestBridge {
    pub(in crate::host) fn waiting_clear_pending(&self, session: TerminalId) -> bool {
        self.handle
            .0
            .pending
            .lock()
            .unwrap()
            .cleared_waiting
            .iter()
            .any(|clear| clear.target == Target::Session(session) && clear.source_prefix.is_none())
    }
    pub(in crate::host) fn new(path: &std::path::Path) -> Result<(Handle, Self), String> {
        let journal = Journal::open(path).map_err(|error| error.to_string())?;
        let (wake, receiver) = mpsc::channel(1);
        let handle = Handle(Arc::new(Shared {
            pending: Mutex::default(),
            review_slots: Arc::new(Semaphore::new(MAX_REVIEW_UPDATES)),
            retained_turn_slots: Arc::new(Semaphore::new(MAX_PENDING)),
            presence: Mutex::default(),
            snapshot: Mutex::default(),
            presenters: Mutex::default(),
            device_notices: Mutex::default(),
            restored: std::sync::atomic::AtomicBool::new(false),
            wake,
        }));
        Ok((
            handle.clone(),
            Self {
                handle,
                _receiver: receiver,
                journal,
            },
        ))
    }

    pub(in crate::host) fn commit_next(
        &mut self,
        policy: &Preferences,
        suppressed: bool,
    ) -> Result<Option<Notice>, String> {
        self.commit_next_with(|journal, event, receipt| {
            let resolved = receipt.resolved;
            record_attention_committed_policy(
                journal,
                event,
                suppressed,
                Some(receipt),
                policy,
                resolved,
            )
        })
    }

    pub(in crate::host) fn commit_next_automation(
        &mut self,
        registry: &super::agent_execution::SharedRegistry,
    ) -> Result<Option<Notice>, String> {
        self.commit_next_with(|journal, event, receipt| {
            record_broker_event(
                journal,
                event,
                false,
                Some(receipt),
                &Preferences::default(),
                || Ok(registry.clone()),
            )
        })
    }

    /// Withdraws the automation notices that are over and publishes the rest,
    /// as the broker does each time it wakes.
    pub(in crate::host) fn reconcile_automations(
        &mut self,
        registry: &super::agent_execution::SharedRegistry,
    ) -> Result<(), String> {
        let mut snapshot = Snapshot {
            notices: self.journal.list()?,
            ..Snapshot::default()
        };
        {
            let registry = registry.lock().unwrap();
            reconcile_automation_attention(
                &mut self.journal,
                &mut snapshot,
                &mut Withdrawals::default(),
                false,
                |id, sequence| registry.automation_attention_resolved(id, sequence),
            )?;
        }
        *self.handle.0.snapshot.lock().unwrap() = snapshot;
        self.handle
            .0
            .restored
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    pub(in crate::host) fn flush_waiting_clears(&mut self) -> Result<(), String> {
        let mut pending = self.handle.0.pending.lock().unwrap();
        commit_waiting_clears(&mut self.journal, &pending.cleared_waiting, |_, _| {})?;
        pending.cleared_waiting.clear();
        Ok(())
    }

    pub(in crate::host) fn flush_direct_events(&mut self) -> Result<Vec<Notice>, String> {
        self.flush_waiting_clears()?;
        let events = std::mem::take(&mut self.handle.0.pending.lock().unwrap().events);
        let mut recorded = Vec::new();
        for event in events.into_values() {
            if let Some(notice) = self.journal.record(event, false)? {
                recorded.push(notice);
            }
        }
        Ok(recorded)
    }

    fn commit_next_with(
        &mut self,
        commit: impl FnOnce(&mut Journal, Event, CommitReceipt) -> Result<Option<Notice>, String>,
    ) -> Result<Option<Notice>, String> {
        self.flush_waiting_clears()?;
        let next = self
            .handle
            .0
            .pending
            .lock()
            .unwrap()
            .committed_events
            .pop_front();
        let Some((event, receipt)) = next else {
            return Ok(None);
        };
        commit(&mut self.journal, event, receipt)
    }

    pub(in crate::host) fn pending_events(&self) -> Vec<Event> {
        self.handle
            .0
            .pending
            .lock()
            .unwrap()
            .committed_events
            .iter()
            .map(|(event, _)| event.clone())
            .collect()
    }

    pub(in crate::host) fn set_stopped(&self, stopped: bool) {
        self.handle.0.pending.lock().unwrap().stopped = stopped;
    }

    pub(in crate::host) fn drop_pending(&self) {
        self.handle
            .0
            .pending
            .lock()
            .unwrap()
            .committed_events
            .clear();
    }

    pub(in crate::host) fn list(&mut self) -> Result<Vec<Notice>, String> {
        self.journal.list()
    }

    pub(in crate::host) fn acknowledge(&mut self, id: Uuid) -> Result<Option<String>, String> {
        self.journal.acknowledge(id)
    }
}

pub(super) const FILE_NAME: &str = "agent-attention.sqlite3";

/// Opens the copy at `path` and reads the notices a start does.
pub(super) fn try_out(path: &std::path::Path) -> Result<(), String> {
    Journal::open(path)
        .map_err(|error| error.to_string())?
        .list()
        .map(drop)
}

/// Writes to the copy at `path` as the broker does.
pub(super) fn try_writing(path: &std::path::Path) -> Result<(), String> {
    let mut journal = Journal::open(path).map_err(|error| error.to_string())?;
    let sessions = [TerminalId::new(), TerminalId::new()];
    // The second takes the place of the first.
    for key in ["try-out:1", "try-out:2"] {
        for session in sessions {
            let event = Event::session(
                session,
                crate::agent::Provider::Claude,
                "/try-out".into(),
                crate::notifications::Evidence {
                    key: key.into(),
                    kind: Kind::Succeeded,
                },
            );
            let notice = journal
                .record(event, false)?
                .ok_or("a notification isn't recorded")?;
            journal.delivered(notice.id)?;
        }
    }
    sessions
        .into_iter()
        .try_for_each(|session| journal.retire(Target::Session(session)))
}

fn journal_path() -> Option<PathBuf> {
    crate::instance::project_dirs().map(|dirs| dirs.data_dir().join(FILE_NAME))
}

/// Clears pre-crash sandbox waiting notices once, on the broker's first
/// successful journal open. Later mid-run reopens must leave live sandbox
/// approvals created during this daemon's lifetime intact.
fn clear_startup_sandbox_waits(
    store: &mut journal::Reopening,
    cleared_startup_sandbox_waits: &mut bool,
    withdrawals: &mut Withdrawals,
    delivery: &mut BTreeMap<Target, Notice>,
) {
    if *cleared_startup_sandbox_waits {
        return;
    }
    let error = match store.journal() {
        Ok(journal) => match journal.acknowledge_sandbox_waiting() {
            Ok(rows) => {
                *cleared_startup_sandbox_waits = true;
                withdraw_sessions(withdrawals, delivery, rows);
                None
            }
            Err(error) => Some(error),
        },
        Err(_) => None,
    };
    if let Some(error) = error {
        store.suspend(error, Instant::now());
    }
}

async fn run(
    shared: Weak<Shared>,
    host: Weak<HostLock>,
    mut receiver: mpsc::Receiver<()>,
    application: crate::notifications::Application,
    path: Option<PathBuf>,
    load_settings: impl FnOnce() -> Result<Preferences, String>,
    connect: impl AsyncFn(
        Weak<Shared>,
        crate::notifications::Application,
        &mut Activation,
    ) -> Result<DesktopBackend, String>,
) {
    let mut store = journal::Reopening::open(path, Instant::now());
    // Work held while the journal is unavailable, applied before the next batch.
    let mut deferred = Pending::default();
    let mut predecessor_retry = None;
    let mut review_retry = None;
    let settings = load_settings();
    let settings_error = settings.as_ref().err().cloned();
    let mut policy = settings.unwrap_or_else(|_| Preferences {
        enabled: false,
        ..Default::default()
    });
    let mut settings_known = settings_error.is_none();
    let mut presence = BTreeMap::<ClientId, Presence>::new();
    let mut proxy = None;
    let mut activation = Activation::default();
    // Events observed during this daemon lifetime, and later the recent ones the
    // last daemon put on no desktop. The rest of the restored attention stays
    // visible in the UI without announcing old backlog.
    let mut catch_up = CatchUp::default();
    let mut delivery = BTreeMap::<Target, Notice>::new();
    let mut delivery_schedule = batching::Schedule::default();
    let mut withdrawals = Withdrawals::default();
    let mut next_attempt = Instant::now();
    let mut retry_delay = RETRY_DELAY;
    let mut withdrawal_retry = None;
    let mut automation_retry = AutomationRetry::default();
    // An inbox snapshot the journal could not reconcile, and when to retry it.
    // The courier publishes again only when its mail changes, so retry on a
    // timer, backing off while a notice stays unreadable. The snapshot is held
    // apart from `deferred`, which later failures in a pass replace.
    let mut inbox_retry: Option<(Instant, InboxAttention)> = None;
    let mut inbox_retry_delay = RETRY_DELAY;
    // What another computer's desktop shows, and when to hand it more after a
    // failure here.
    let mut handover = presenters::Handover::default();
    let mut told_attended = None;
    let started = Instant::now();
    let mut next_handover = started;
    let mut portal_problem: Option<String> = None;
    // The latest notice of each group this daemon put on its own desktop, so
    // that one handed to another computer leaves it.
    let mut on_desktop = BTreeMap::<Uuid, Uuid>::new();
    let mut snapshot = Snapshot {
        diagnostic: settings_error.clone(),
        ..Default::default()
    };
    let mut review_monitor = ReviewMonitor::default();
    let mut cleared_startup_sandbox_waits = false;
    clear_startup_sandbox_waits(
        &mut store,
        &mut cleared_startup_sandbox_waits,
        &mut withdrawals,
        &mut delivery,
    );
    let retrying = store.retry_at().is_some();
    match store.journal() {
        Ok(journal) => {
            if let Err(error) = restore(journal, &policy, &mut snapshot, &mut withdrawals) {
                next_attempt = Instant::now() + RETRY_DELAY;
                withdrawal_retry = Some((next_attempt, error.clone()));
                snapshot.diagnostic = Some(error);
            }
            if settings_error.is_none() {
                // The last daemon may have ended before it applied them.
                retract_refused(&policy, &snapshot, &mut withdrawals, |_| false);
            }
            catch_up.read(
                journal,
                &shared,
                &mut snapshot,
                started + presenters::RETURN,
            );
            restore_automation_attention(
                journal,
                &host,
                &mut snapshot,
                &mut withdrawals,
                true,
                &mut automation_retry,
            );
            expire_review_notices(
                &mut review_monitor,
                journal,
                &mut snapshot,
                &mut withdrawals,
            );
        }
        Err(error) => {
            if !retrying && let Some(shared) = shared.upgrade() {
                shared.review_slots.close();
            }
            snapshot.diagnostic = Some(error.to_owned());
        }
    }
    publish(&shared, &host, snapshot.clone());
    if store.is_open() {
        if let Some(shared) = shared.upgrade() {
            shared
                .restored
                .store(true, std::sync::atomic::Ordering::Release);
        }
        if let Some(host) = host.upgrade() {
            super::work::merged_notices::settings_changed(&host);
        }
    }
    'broker: while wait_for_work(
        &mut receiver,
        store.retry_at().or_else(|| {
            if !store.is_open() {
                // Delivery and journal maintenance deadlines cannot advance
                // while the journal is permanently unavailable.
                return None;
            }
            let own_earliest = if proxy.is_none() {
                next_attempt
            } else {
                started
            };
            delivery_deadline(
                &delivery,
                &delivery_schedule,
                &deferred.review_updates,
                |notice| {
                    // Its own failing desktop doesn't delay what another shows.
                    Some(if handover.presenter(notice).is_some() {
                        next_handover
                    } else {
                        own_earliest
                    })
                },
            )
            .into_iter()
            .chain(
                (proxy.is_none()
                    && (!withdrawals.is_empty()
                        || device_notices(&shared, |devices| devices.has_stale())
                            .unwrap_or(false)))
                .then_some(next_attempt),
            )
            .chain(
                presenters(&shared, |presenters| presenters.deadline())
                    .flatten()
                    .map(|due| due.max(next_handover)),
            )
            .chain(predecessor_retry.as_ref().map(|(due, _)| *due))
            .chain(withdrawal_retry.as_ref().map(|(due, _)| *due))
            .chain(automation_retry.deadline())
            .chain(catch_up.deadline())
            .chain(device_notices(&shared, |devices| devices.left_due()).flatten())
            .chain(inbox_retry.as_ref().map(|(due, _)| *due))
            .chain(review_retry.as_ref().map(|(due, _)| *due))
            .chain(review_monitor.deadline().filter(|_| review_retry.is_none()))
            .min()
        }),
    )
    .await
    {
        let Some(core) = shared.upgrade() else {
            break;
        };
        let mut pending = std::mem::take(&mut deferred).followed_by(take_pending(&core));
        // A newer courier publication replaces a held snapshot, which is
        // otherwise retried once due; a failure below holds it again.
        if pending.inboxes.is_some() {
            inbox_retry = None;
        } else if inbox_retry
            .as_ref()
            .is_some_and(|(due, _)| *due <= Instant::now())
        {
            pending.inboxes = inbox_retry.take().map(|(_, inboxes)| inboxes);
        }
        let current_presence = pending.presence_changed.then(|| {
            core.presence
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        });
        drop(core);
        if pending.stopped {
            if !pending.cleared_waiting.is_empty()
                || !pending.predecessor_reads.is_empty()
                || !pending.acknowledged.is_empty()
                || !pending.review_updates.is_empty()
                || !pending.started_turns.is_empty()
                || !pending.retained_turns.is_empty()
                || !pending.retired.is_empty()
                || pending
                    .events
                    .keys()
                    .any(|target| matches!(target, Target::Session(_)))
            {
                match store.journal_for_shutdown() {
                    Ok(journal) => {
                        settle_attention_at_shutdown(&shared, journal, &mut pending);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "could not reopen attention journal at shutdown")
                    }
                }
            }
            break;
        }
        if let Some(owner) = pending.portal_owner.take()
            && activation.portal_changed(owner)
        {
            // Register with the new portal before anything else calls it, or
            // it identifies this connection without the application ID.
            proxy = None;
            next_attempt = Instant::now();
        }
        if let Some(recovered) = store.reopen_if_due(Instant::now()) {
            clear_startup_sandbox_waits(
                &mut store,
                &mut cleared_startup_sandbox_waits,
                &mut withdrawals,
                &mut delivery,
            );
            if let Ok(journal) = store.journal() {
                tracing::info!(error = %recovered, "the notification journal is available again");
                // The journal error replaced any settings error at startup;
                // recovering the journal shows that one again.
                if snapshot.diagnostic.as_ref() == Some(&recovered) {
                    snapshot.diagnostic.clone_from(&settings_error);
                }
                if let Err(error) = restore(journal, &policy, &mut snapshot, &mut withdrawals) {
                    snapshot.diagnostic = Some(error);
                }
                catch_up.read(
                    journal,
                    &shared,
                    &mut snapshot,
                    started + presenters::RETURN,
                );
                restore_automation_attention(
                    journal,
                    &host,
                    &mut snapshot,
                    &mut withdrawals,
                    true,
                    &mut automation_retry,
                );
                publish(&shared, &host, snapshot.clone());
                if let Some(shared) = shared.upgrade() {
                    shared
                        .restored
                        .store(true, std::sync::atomic::Ordering::Release);
                }
                if let Some(host) = host.upgrade() {
                    super::work::merged_notices::settings_changed(&host);
                }
            }
        }
        let retrying = store.retry_at().is_some();
        let journal = match store.journal() {
            Ok(journal) => journal,
            Err(error) => {
                predecessor_retry = None;
                let error = error.to_owned();
                if !retrying && let Some(shared) = shared.upgrade() {
                    shared.review_slots.close();
                }
                if snapshot.diagnostic.as_deref() != Some(error.as_str()) {
                    snapshot.diagnostic = Some(error.clone());
                    publish(&shared, &host, snapshot.clone());
                }
                for (_, receipt) in pending.committed_events.drain(..) {
                    receipt.finish(Err(error.clone()));
                }
                if !retrying {
                    for turn in pending.retained_turns.drain(..) {
                        turn.receipt.finish(Err(error.clone()));
                    }
                }
                // Without a journal there is no backlog to deliver, but the
                // portal may be fine, so a test is still answered by the portal
                // itself rather than dropped as if the broker had stopped.
                if !pending.tests.is_empty() {
                    if proxy.is_none() {
                        match connect(shared.clone(), application, &mut activation).await {
                            Ok(connected) => proxy = Some(connected),
                            Err(error) => {
                                answer_tests(&pending.tests, &TestOutcome::Unavailable(error))
                            }
                        }
                    }
                    if let Some(backend) = &proxy {
                        let outcome = send_test(backend).await;
                        if outcome != TestOutcome::Sent {
                            proxy = None;
                        }
                        answer_tests(&pending.tests, &outcome);
                    }
                }
                if retrying {
                    deferred = pending.deferred();
                }
                continue;
            }
        };
        if let Err(error) =
            commit_waiting_clears(journal, &pending.cleared_waiting, |target, id| {
                if delivery.get(target).is_some_and(|notice| notice.id == id) {
                    delivery.remove(target);
                }
                withdraw_target(&mut withdrawals, id, target);
            })
        {
            snapshot.diagnostic = Some(error.clone());
            publish(&shared, &host, snapshot.clone());
            proxy = None;
            next_attempt = store.retry_failed_write(error, Instant::now());
            // Reapply these clears before a later request for the same
            // conversation is allowed to commit. Retained receipts can replay.
            deferred = pending.deferred();
            continue;
        }
        pending.cleared_waiting.clear();
        if let Some(current) = current_presence {
            for (client, update) in &current {
                if settle_attention_at_shutdown(&shared, journal, &mut pending) {
                    return;
                }
                if presence.is_empty() {
                    next_attempt = Instant::now();
                    retry_delay = RETRY_DELAY;
                }
                let changed = presence.get(client).is_none_or(|old| {
                    old.sessions != update.sessions || old.destination() != update.destination()
                });
                let sessions = if changed {
                    update.sessions.clone()
                } else {
                    update.focused.into_iter().collect()
                };
                if let Err(error) = journal.remember_window(sessions, &update.window) {
                    snapshot.diagnostic = Some(error);
                }
            }
            presence = current;
        }
        handover.to = presenters(&shared, |presenters| {
            // Windows that were open before this daemon come back to it.
            presenters.attend(
                &presence,
                Instant::now(),
                started.elapsed() < presenters::RETURN,
            );
            handover.attended = presenters.attended(Instant::now());
            presenters.elected()
        })
        .flatten();
        match pending.flush_started_turns(journal) {
            Ok(rows) => withdraw_sessions(&mut withdrawals, &mut delivery, rows),
            Err(error) => {
                // A later outcome may replace the unread notice for this
                // same session. Hold it until the earlier boundary commits.
                snapshot.diagnostic = Some(error.clone());
                publish(&shared, &host, snapshot.clone());
                answer_tests(&pending.tests, &TestOutcome::Unavailable(error.clone()));
                store.suspend(error, Instant::now());
                deferred = pending.deferred();
                continue;
            }
        }
        if pending.reload {
            let settings = pending.preferences.take().map_or_else(preferences, Ok);
            settings_known = settings.is_ok();
            match settings {
                Ok(settings) => policy = settings,
                Err(error) => {
                    policy.enabled = false;
                    snapshot.diagnostic = Some(error);
                }
            }
            if !policy.message_previews {
                revoke_previews(&mut snapshot, &mut withdrawals);
                if let Err(error) = journal.clear_content() {
                    snapshot.diagnostic = Some(error);
                }
                for notice in delivery.values_mut() {
                    notice.event.stop_quoting();
                }
            }
            // Disabling delivery or a category also retracts its already
            // published desktop group.
            retract_refused(&policy, &snapshot, &mut withdrawals, |event| {
                handover.read(&presence, event)
            });
            next_attempt = Instant::now();
            retry_delay = RETRY_DELAY;
        }
        let reconciling = pending.inboxes.is_some();
        match pending.reconcile_inboxes(journal) {
            Ok(()) if reconciling => inbox_retry_delay = RETRY_DELAY,
            Ok(()) => {}
            Err(error) => {
                snapshot.diagnostic = Some(error);
                inbox_retry = pending
                    .inboxes
                    .take()
                    .map(|inboxes| (Instant::now() + inbox_retry_delay, inboxes));
                inbox_retry_delay = (inbox_retry_delay * 2).min(Duration::from_secs(300));
            }
        }
        // Finish any marker proved by the closing actor while its durable
        // replay fence still exists. A replacement marker follows retirement.
        if let Err(error) = pending.flush_retained_turns(journal, true, |rows| {
            withdraw_sessions(&mut withdrawals, &mut delivery, rows);
        }) {
            snapshot.diagnostic = Some(error.clone());
            publish(&shared, &host, snapshot.clone());
            answer_tests(&pending.tests, &TestOutcome::Unavailable(error.clone()));
            proxy = None;
            next_attempt = store.retry_failed_write(error, Instant::now());
            deferred = pending.deferred();
            continue;
        }
        while !pending.retired.is_empty() {
            if settle_attention_at_shutdown(&shared, journal, &mut pending) {
                return;
            }
            let target = match pending.commit_next_retirement(journal) {
                Ok(Some(target)) => target,
                Ok(None) => break,
                Err(error) => {
                    snapshot.diagnostic = Some(error.clone());
                    publish(&shared, &host, snapshot.clone());
                    answer_tests(&pending.tests, &TestOutcome::Unavailable(error.clone()));
                    proxy = None;
                    next_attempt = store.retry_failed_write(error, Instant::now());
                    deferred = pending.deferred();
                    continue 'broker;
                }
            };
            let retired_key = target.storage_key();
            delivery.retain(|queued, _| queued.storage_key() != retired_key);
            if let Some(old) = snapshot
                .notices
                .iter()
                .find(|notice| notice.event.target.storage_key() == retired_key)
            {
                withdraw_notice(&mut withdrawals, old);
            }
        }
        match apply_predecessor_reads(
            journal,
            &mut pending.predecessor_reads,
            &mut delivery,
            |id, session| {
                withdraw_target(&mut withdrawals, id, &Target::Session(session));
            },
        ) {
            Ok(()) => {
                if let Some((_, error)) = predecessor_retry.take()
                    && snapshot.diagnostic.as_ref() == Some(&error)
                {
                    snapshot.diagnostic.clone_from(&settings_error);
                }
            }
            Err(error) => {
                deferred.read_predecessors(pending.predecessor_reads.clone());
                let now = Instant::now();
                let due = predecessor_retry
                    .as_ref()
                    .map(|(due, _)| *due)
                    .filter(|due| *due > now)
                    .unwrap_or(now + RETRY_DELAY);
                snapshot.diagnostic = Some(error.clone());
                predecessor_retry = Some((due, error));
            }
        }
        for id in pending.acknowledged.clone() {
            if settle_attention_at_shutdown(&shared, journal, &mut pending) {
                return;
            }
            delivery.retain(|_, notice| notice.id != id);
            // A failure retries along with conversation reads, whose own
            // failure in this pass already set the deadline.
            if let Err(error) = pending.commit_acknowledgement(journal, id)
                && predecessor_retry.is_none()
            {
                snapshot.diagnostic = Some(error.clone());
                predecessor_retry = Some((Instant::now() + RETRY_DELAY, error));
            }
            if let Some(notice) = snapshot.notices.iter().find(|notice| notice.id == id) {
                withdraw_notice(&mut withdrawals, notice);
            }
        }
        deferred.acknowledged.extend(&pending.acknowledged);
        if settle_attention_at_shutdown(&shared, journal, &mut pending) {
            return;
        }
        if let Err(error) = pending.flush_retained_turns(journal, false, |rows| {
            withdraw_sessions(&mut withdrawals, &mut delivery, rows);
        }) {
            snapshot.diagnostic = Some(error.clone());
            publish(&shared, &host, snapshot.clone());
            answer_tests(&pending.tests, &TestOutcome::Unavailable(error.clone()));
            proxy = None;
            next_attempt = store.retry_failed_write(error, Instant::now());
            deferred = pending.deferred();
            continue;
        }
        let now = Instant::now();
        if review_retry.as_ref().is_none_or(|(due, _)| *due <= now) {
            match apply_review_updates(
                &mut review_monitor,
                journal,
                &mut snapshot,
                &mut withdrawals,
                &mut pending.review_updates,
                ReviewDelivery {
                    pending: &mut delivery,
                    schedule: &mut delivery_schedule,
                    presence: &presence,
                    policy: &policy,
                    handover: &handover,
                },
            ) {
                Ok(()) => {
                    if let Some((_, error)) = review_retry.take()
                        && snapshot.diagnostic.as_ref() == Some(&error)
                    {
                        snapshot.diagnostic.clone_from(&settings_error);
                    }
                }
                Err(error) => {
                    snapshot.diagnostic = Some(error.clone());
                    review_retry = Some((Instant::now() + RETRY_DELAY, error));
                }
            }
        }
        while !pending.events.is_empty() || !pending.committed_events.is_empty() {
            if settle_attention_at_shutdown(&shared, journal, &mut pending) {
                return;
            }
            let (mut event, receipt) = pending.next_event().expect("checked that an event remains");
            // Someone who turned off what waits for them still hears that the
            // agent finished, which an unread request would keep from them.
            if !policy.waiting && event.evidence.is_saved_request() {
                continue;
            }
            name_conversation(&host, &mut event);
            let focused = handover.read(&presence, &event);
            let suppressed = !handover.allows_new(&policy, event.evidence.kind, focused);
            let resolved = receipt.as_ref().is_some_and(|receipt| receipt.resolved);
            let direct_session = receipt.is_none() && matches!(event.target, Target::Session(_));
            let recorded = if direct_session {
                record_session_outcome(journal, &mut pending, event, suppressed, &policy)
            } else {
                record_broker_event(journal, event, suppressed, receipt, &policy, || {
                    let host = host.upgrade().ok_or("The daemon has stopped")?;
                    super::agent_execution::registry(&host)
                })
            };
            match recorded {
                Ok(Some(notice)) => {
                    let key = notice.event.target.storage_key();
                    delivery.retain(|queued, _| queued.storage_key() != key);
                    if let Some(old) = snapshot
                        .notices
                        .iter()
                        .find(|old| old.event.target.storage_key() == key)
                    {
                        if suppressed || resolved {
                            withdraw_notice(&mut withdrawals, old);
                        } else {
                            queue_withdrawal(&mut withdrawals, old.id);
                        }
                    }
                    if !suppressed && !resolved {
                        delivery_schedule.update(
                            notice.event.target(),
                            notice.event.evidence.kind,
                            Instant::now(),
                        );
                        delivery.insert(notice.event.target(), notice);
                    }
                }
                Ok(None) => {}
                Err(error) if direct_session => {
                    snapshot.diagnostic = Some(error.clone());
                    publish(&shared, &host, snapshot.clone());
                    answer_tests(&pending.tests, &TestOutcome::Unavailable(error.clone()));
                    proxy = None;
                    next_attempt = store.retry_failed_write(error, Instant::now());
                    deferred = pending.deferred();
                    continue 'broker;
                }
                Err(error) => snapshot.diagnostic = Some(error),
            }
        }
        match journal.list() {
            Ok(notices) => snapshot.notices = notices,
            Err(error) => snapshot.diagnostic = Some(error),
        }
        // An admitted watcher renewal must reach the journal before expiry.
        if review_retry.is_none() {
            let retired_review_ids = expire_review_notices(
                &mut review_monitor,
                journal,
                &mut snapshot,
                &mut withdrawals,
            );
            if !retired_review_ids.is_empty() {
                delivery.retain(|_, notice| !retired_review_ids.contains(&notice.id));
            }
        }
        restore_automation_attention(
            journal,
            &host,
            &mut snapshot,
            &mut withdrawals,
            false,
            &mut automation_retry,
        );
        if let Some(untold) = catch_up.take_due(Instant::now()) {
            queue_untold(
                &untold,
                &snapshot,
                &mut delivery,
                &mut delivery_schedule,
                Instant::now(),
            );
            if let Some(host) = host.upgrade() {
                tell_of_saved_requests(&host, journal);
            }
        }
        let persisted_withdrawals = match reserve_withdrawals(journal, &snapshot, &mut withdrawals)
        {
            Ok(groups) => {
                if let Some((_, error)) = withdrawal_retry.take()
                    && snapshot.diagnostic.as_deref() == Some(error.as_str())
                {
                    snapshot.diagnostic = settings_error.clone();
                }
                groups
            }
            Err(error) => {
                // The same stable desktop group may still have an older
                // withdrawal in the journal. Wait before publishing or
                // activating another notice on that group.
                snapshot.diagnostic = Some(error.clone());
                if !policy.message_previews {
                    for notice in &mut snapshot.notices {
                        notice.event.stop_quoting();
                    }
                }
                publish(&shared, &host, snapshot.clone());
                answer_tests(&pending.tests, &TestOutcome::Unavailable(error.clone()));
                proxy = None;
                next_attempt = Instant::now() + retry_delay;
                next_handover = next_attempt;
                withdrawal_retry = Some((next_attempt, error));
                retry_delay = (retry_delay * 2).min(Duration::from_secs(300));
                deferred.review_updates = std::mem::take(&mut pending.review_updates);
                continue;
            }
        };
        pending
            .actions
            .retain(|(id, _)| !persisted_withdrawals.contains(id));
        if !policy.message_previews {
            for notice in &mut snapshot.notices {
                notice.event.stop_quoting();
            }
        }
        for notice in delivery.values_mut() {
            if let Some(current) = snapshot
                .notices
                .iter()
                .find(|current| current.id == notice.id)
            {
                *notice = current.clone();
            }
        }
        let now = Instant::now();
        let settled = presenters(&shared, |presenters| {
            let settled = presenters.settle(&snapshot, |kind| policy.allows(kind, false), now);
            handover.kept.clone_from(presenters.kept());
            // One that didn't answer in time isn't handed anything now.
            handover.to = presenters.elected();
            handover.attended = presenters.attended(Instant::now());
            // A window that reconnects can hold what this desktop took over
            // meanwhile, or was about to.
            for notice in &snapshot.notices {
                if presenters.holds(notice.id) {
                    delivery.retain(|_, waiting| waiting.id != notice.id);
                    let group = batching::desktop_id(&notice.event.target);
                    if on_desktop.remove(&group).is_some() {
                        withdrawals.group(group);
                    }
                }
            }
            settled
        })
        .unwrap_or_default();
        // Each window asks whether it is in use when it hears of a change.
        let mut presented_changed = settled.changed || handover.attended != told_attended;
        told_attended = handover.attended;
        for notice in settled.reclaimed {
            let group = batching::desktop_id(&notice.event.target);
            if on_desktop.get(&group) != Some(&notice.id)
                && !delivery.values().any(|waiting| waiting.id == notice.id)
            {
                delivery_schedule.update(notice.event.target(), notice.event.evidence.kind, now);
                delivery.insert(notice.event.target(), notice);
            }
        }
        // Bound desktop retries to the current projection across disconnected
        // batches, including when durable unread session attention spills over.
        let retained = snapshot
            .notices
            .iter()
            .map(|notice| notice.id)
            .collect::<BTreeSet<_>>();
        delivery.retain(|_, notice| !notice.acknowledged && retained.contains(&notice.id));
        // One yet to be shown says what its notice says by now.
        for notice in &snapshot.notices {
            if matches!(notice.event.target, Target::AgentRun(_))
                && let Some(waiting) = delivery.get_mut(&notice.event.target)
                && waiting.id == notice.id
            {
                waiting.event.content.clone_from(&notice.event.content);
            }
        }
        // A delayed completion stops being a desktop alert once the user has
        // returned to that pane or disabled its category.
        let dropped = drop_unwanted(journal, &mut delivery, settings_known, |notice| {
            let focused = handover.read(&presence, &notice.event);
            handover.allows(&policy, notice, focused)
        });
        if let Err(error) = dropped {
            snapshot.diagnostic = Some(error);
        }
        let handed = |notice: &Notice| handover.presenter(notice).is_some();
        if handover.to.is_some()
            && delivery.values().all(handed)
            && snapshot.diagnostic.is_some()
            && snapshot.diagnostic == portal_problem
        {
            // Nothing is missed: another desktop shows them.
            snapshot.diagnostic.clone_from(&settings_error);
        }
        let mut device_steps = device_notices(&shared, |devices| devices.steps(&policy, &snapshot))
            .unwrap_or_default();
        let deliverable = delivery_deadline(
            &delivery,
            &delivery_schedule,
            &pending.review_updates,
            |notice| (!handed(notice)).then_some(started),
        )
        .is_some_and(|due| due <= now);
        let own_due = (deliverable || !withdrawals.is_empty()) && now >= next_attempt;
        let backlog_due = own_due || (device_steps.need_desktop() && now >= next_attempt);
        // A test is a person asking right now, so it retries a portal that
        // the backlog is still backing off from. Its failure is answered to
        // that person rather than raised as every window's diagnostic, and
        // leaves the backlog's schedule alone.
        // A device's window asks just as directly, and tells the device when
        // the answer is no.
        if proxy.is_none()
            && (backlog_due || !pending.tests.is_empty() || !device_steps.waiting.is_empty())
        {
            match connect(shared.clone(), application, &mut activation).await {
                Ok(connected) => {
                    proxy = Some(connected);
                    portal_problem = None;
                    snapshot.diagnostic = None;
                    retry_delay = RETRY_DELAY;
                }
                Err(error) => {
                    answer_tests(&pending.tests, &TestOutcome::Unavailable(error.clone()));
                    device_steps.answer(&Err(error.clone()));
                    if backlog_due {
                        if deliverable || (own_due && handover.to.is_none()) {
                            snapshot.diagnostic = Some(error.clone());
                        }
                        portal_problem = Some(error);
                        next_attempt = Instant::now() + retry_delay;
                        retry_delay = (retry_delay * 2).min(Duration::from_secs(300));
                    }
                }
            }
        }
        if handover.to.is_some() || proxy.is_some() {
            let mut failed = false;
            // Ahead of the backlog, so the answer is not held behind it.
            if !pending.tests.is_empty()
                && let Some(backend) = &proxy
            {
                let outcome = send_test(backend).await;
                failed = outcome != TestOutcome::Sent;
                answer_tests(&pending.tests, &outcome);
            }
            // Yield to coalesced lifecycle/focus/acknowledgment work between
            // bounded batches, rather than delaying it behind thousands of alerts.
            // A portal that just failed the test is dropped below, not
            // handed the backlog as well.
            let mut batch = Vec::new();
            if handover.to.is_some() && next_handover <= now {
                // What this desktop still has to withdraw holds up nothing
                // on another.
                batch = delivery_batch(
                    &delivery,
                    &delivery_schedule,
                    &Withdrawals::default(),
                    &pending.review_updates,
                    Instant::now(),
                    handed,
                );
            }
            if proxy.is_some() && !failed {
                batch.extend(delivery_batch(
                    &delivery,
                    &delivery_schedule,
                    &withdrawals,
                    &pending.review_updates,
                    Instant::now(),
                    |notice| !handed(notice),
                ));
            }
            for notice in batch {
                if settle_attention_at_shutdown(&shared, journal, &mut pending) {
                    return;
                }
                // Portal connection and test delivery can each await.
                // Check for settlements accepted while this batch was paused.
                if shared_review_census_pending(&shared, &notice.event.target) {
                    // Its queued wake will apply the census, or defer this
                    // target until the journal retry. Leave delivery pending.
                    continue;
                }
                if session_settlement_admitted(&shared, &notice.event) {
                    delivery.remove(&notice.event.target);
                    continue;
                }
                // A retained marker can be a replay. Let the journal admit it
                // before sending, without discarding a potentially newer toast.
                if retained_turn_pending(&shared, &notice.event) {
                    continue;
                }
                if let Target::Automation { id, sequence } = notice.event.target {
                    let resolved = host
                        .upgrade()
                        .ok_or_else(|| "The daemon has stopped".to_owned())
                        .and_then(|host| super::agent_execution::registry(&host))
                        .and_then(|registry| {
                            registry
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .automation_attention_resolved(id, sequence)
                        });
                    match resolved {
                        Ok(true) => {
                            let result = discard_resolved_delivery(
                                journal,
                                &mut snapshot,
                                &mut withdrawals,
                                &mut delivery,
                                &notice,
                            );
                            if result.is_err() {
                                automation_retry.update(result, &mut snapshot, Instant::now());
                            }
                            continue;
                        }
                        Ok(false) => {}
                        Err(error) => {
                            snapshot.diagnostic = Some(error);
                            failed = true;
                            next_handover = Instant::now() + RETRY_DELAY;
                            break;
                        }
                    }
                }
                let group = batching::desktop_id(&notice.event.target);
                let sent = match (handover.presenter(&notice), &proxy) {
                    (Some(presenter), _) => {
                        let carried = presenters(&shared, |presenters| {
                            presenters.show(presenter.client, notice.clone(), Instant::now())
                        });
                        if carried != Some(true) {
                            // The next pass finds it kept here.
                            continue;
                        }
                        presented_changed = true;
                        if on_desktop.remove(&group).is_some() {
                            withdrawals.group(group);
                        }
                        Ok(())
                    }
                    (None, Some(backend)) => {
                        let sent =
                            send(backend, &Toast::of(&notice), activation.receives_actions()).await;
                        if sent.is_ok() {
                            on_desktop.insert(group, notice.id);
                            presenters(&shared, |presenters| presenters.keep(notice.id));
                        }
                        sent
                    }
                    (None, None) => break,
                };
                match sent {
                    Ok(()) => {
                        delivery.remove(&notice.event.target());
                        if let Err(error) = journal.delivered(notice.id) {
                            snapshot.diagnostic = Some(error);
                        }
                    }
                    Err(error) => {
                        snapshot.diagnostic = Some(error);
                        failed = true;
                        break;
                    }
                }
            }
            // Cleanup is bounded like delivery. A desktop that stops answering
            // cannot hold daemon shutdown behind thousands of remove calls.
            for _ in 0..8 {
                if settle_attention_at_shutdown(&shared, journal, &mut pending) {
                    return;
                }
                if failed {
                    break;
                }
                let Some(backend) = &proxy else {
                    break;
                };
                let Some(entry) = withdrawals.pop_first() else {
                    break;
                };
                let result = remove(backend, entry.id())
                    .await
                    .and_then(|()| journal.finish_group_withdrawal(entry.id()));
                if let Err(error) = result {
                    withdrawals.requeue(entry);
                    snapshot.diagnostic = Some(error);
                    failed = true;
                    break;
                }
            }
            if !failed && let Some(backend) = &proxy {
                // Noted before any is shown: a window that is gone after the
                // next start asks for none of them, and they'd stay for good.
                if let Err(error) = journal.remember_device_toasts(device_steps.toasts()) {
                    tracing::warn!(%error, "could not note the notices of devices about to be shown");
                }
                let outcome = device_notices::carry_out(
                    &device_steps,
                    backend,
                    activation.receives_actions(),
                    |id, posted| {
                        if posted.is_none()
                            && let Err(error) = journal.forget_device_toast(id)
                        {
                            tracing::warn!(%error, "could not forget a device's notice");
                        }
                        device_notices(&shared, |devices| devices.note(id, posted));
                    },
                )
                .await;
                failed = outcome.is_err();
                device_steps.answer(&outcome);
            }
            if failed {
                proxy = None;
                next_attempt = Instant::now() + retry_delay;
                retry_delay = (retry_delay * 2).min(Duration::from_secs(300));
            } else if (delivery_deadline(
                &delivery,
                &delivery_schedule,
                &pending.review_updates,
                |notice| {
                    if handed(notice) {
                        Some(next_handover)
                    } else {
                        proxy.is_some().then_some(started)
                    }
                },
            )
            .is_some_and(|due| due <= Instant::now())
                || (!withdrawals.is_empty() && proxy.is_some()))
                && let Some(shared) = shared.upgrade()
            {
                let _ = shared.wake.try_send(());
            }
        }
        device_steps.answer(&Err(
            "This computer's desktop notifications are not answering".into(),
        ));
        match journal.list() {
            Ok(notices) => snapshot.notices = notices,
            Err(error) => snapshot.diagnostic = Some(error),
        }
        restore_automation_attention(
            journal,
            &host,
            &mut snapshot,
            &mut withdrawals,
            false,
            &mut automation_retry,
        );
        if !withdrawals.is_empty()
            && proxy.is_some()
            && let Some(shared) = shared.upgrade()
        {
            let _ = shared.wake.try_send(());
        }
        if !policy.message_previews {
            for notice in &mut snapshot.notices {
                notice.event.stop_quoting();
            }
        }
        for (action, token) in pending.actions {
            if let Some(posted) =
                device_notices(&shared, |devices| devices.posted(action)).flatten()
            {
                match crate::instance::activate_window_notice(
                    &posted.window,
                    posted.notice,
                    token.as_deref(),
                ) {
                    Ok(true) => {}
                    // Its notices are already on their way off the desktop.
                    Ok(false) => tracing::debug!("a device's notice was opened after its window"),
                    Err(error) => {
                        tracing::warn!(%error, "could not open a device's notice in its window");
                    }
                }
                continue;
            }
            if let Some(notice) = action_notice(&snapshot, action)
                && let Some(host) = host.upgrade()
            {
                let window = match route_notification_action(&host, notice) {
                    Ok(Some(window)) => window,
                    Ok(None) => continue,
                    Err(error) => {
                        snapshot.diagnostic = Some(error);
                        continue;
                    }
                };
                // Activation and the matched executable handshake can wait;
                // they never run under the daemon's session lock.
                match crate::instance::activate_destination(&window, token.as_deref()) {
                    Ok(true) => {}
                    Ok(false) => {
                        if let Err(error) = crate::instance::launch_notification_destination(
                            &window,
                            token.as_deref(),
                        ) {
                            tracing::warn!(%error, "could not launch notification destination");
                            snapshot.diagnostic =
                                Some(format!("Could not open the notification's window: {error}"));
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "could not activate notification destination");
                        snapshot.diagnostic = Some(format!(
                            "Could not activate the notification's window: {error}"
                        ))
                    }
                }
            }
        }
        let delivery_groups = delivery
            .keys()
            .map(batching::desktop_id)
            .collect::<BTreeSet<_>>();
        delivery_schedule.retain(|group| delivery_groups.contains(group));
        let current_groups = snapshot
            .notices
            .iter()
            .map(|notice| batching::desktop_id(&notice.event.target))
            .collect::<BTreeSet<_>>();
        on_desktop.retain(|group, _| current_groups.contains(group));
        // Keep the unfinished FIFO in this batch until all shutdown checks are done.
        deferred.review_updates = std::mem::take(&mut pending.review_updates);
        publish(&shared, &host, snapshot.clone());
        if presented_changed && let Some(host) = host.upgrade() {
            // The window showing them reads the list again.
            host.watchers().notifications_changed();
        }
    }
}

#[cfg(test)]
mod tests;
