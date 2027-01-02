pub(super) mod execution;
pub(super) mod inventory;
#[cfg(all(test, target_os = "linux"))]
mod paired_upgrade_tests;
mod presentation;
mod redraw;
mod spawn;
mod upgrade;
pub(in crate::host) use redraw::acknowledge_redraw;
#[cfg(test)]
pub(in crate::host) use redraw::record_event;
use redraw::*;
use spawn::*;
pub(super) use spawn::{
    retry_pending_terminal_save, spawn_codex_view_reserved, spawn_console_replacement,
    spawn_handoff_terminal, spawn_pending_terminal, spawn_recovered_terminal, spawn_terminal_retry,
    spawn_terminal_view_owned, validate_launch, validate_spawn_options,
};
pub(crate) use spawn::{send_error, spawn_terminal};
#[cfg(target_os = "linux")]
pub(super) use upgrade::reconcile_reopened_terminal_authority;
#[cfg(all(test, target_os = "linux"))]
pub(in crate::host) use upgrade::restore_upgrade_with_process_fixture;
use upgrade::*;
pub(super) use upgrade::{
    DeliberateClose, PairedCodex, RestoredUpgrade, confirmed_preparation_refusal,
    finish_upgrade_until, forget_deliberate_close, forget_deliberate_close_for_reopened,
    loses_carried_terminal, prepare_preserving_upgrade, prepare_upgrade,
    preservation_directory_refusal, restore_orphaned_holders, restore_orphaned_holders_preserving,
    restore_upgrade_with_digest, retire_recovered_upgrade_chat, retire_stopped_upgrade_chat,
    retire_unattached_upgrade_chat, stopped_upgrade_reason, terminal_checkpoint,
    terminal_input_busy, unresolved_checkpoint,
};
pub(in crate::host) use upgrade::{adopt_orphaned_holder, adopt_prepared_terminal};
#[cfg(target_os = "macos")]
pub(super) use upgrade::{
    finish_installed_carried_terminals, parked_native_roster_matches,
    stage_installed_carried_terminals,
};
#[cfg(test)]
pub(super) use upgrade::{finish_upgrade, prepare_upgrade_with, restore_upgrade};
mod removal;
mod retention;
pub(super) mod services;
pub(super) use retention::{Retirement, TerminalRetirements};
mod setup_restore;
mod setup_start;
pub(in crate::host) mod side_by_side;
mod subscriptions;
mod transcript;
pub(in crate::host) mod watchers;
#[cfg(all(test, target_os = "linux"))]
pub(super) use presentation::LONGEST_START;
pub(super) use presentation::snapshot as client_snapshot;
#[cfg(test)]
use std::fs;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque, btree_map::Entry},
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use subscriptions::Subscriptions;
#[cfg(test)]
pub(super) use transcript::before_metadata_read;
pub(super) use transcript::{DescriptorProjection, resolve_current_transcript};

#[cfg(test)]
use crate::terminal_ipc::MobileBridgeEndpoints;
#[cfg(test)]
use crate::workspace_model::WorkspaceModel;
use crate::{
    model::{
        CardId, DaemonRun, DaemonTurn, HostSessionProof, TerminalContinuity, TerminalExit,
        TerminalId, TerminalSession,
    },
    terminal::{RenderSnapshot, TerminalConfig, TerminalEvent, TerminalHandle, TerminalSendError},
    terminal_ipc::{
        MobileWatch, ProtocolError, ProtocolErrorCode, ServerMessage, ShutdownCapability,
        ShutdownOperation, ShutdownOutcome, ShutdownPreflight, StartupState, TerminalDescriptor,
        TerminalSnapshot, TerminalSpawnOptions, TerminalVisibility, WireTerminalEvent,
    },
    workspace_model::{ModelEdit, views::CapturedTerminalSource},
};

use super::{
    delivery::{DEFAULT_CLIENT_QUEUE_CAPACITY, DeliveryQueue, Outbound},
    taking_up::TakingUp,
};
pub(super) mod update;

const EVENT_REPLAY_CAPACITY: usize = 256;
const MAX_TERMINAL_CONVERSATION_ORIGINS: usize = 256;
pub(super) const MAX_TERMINALS: usize = 1024;
const SHUTDOWN_CONFIRMATION_TTL: Duration = Duration::from_secs(60);
const MAX_SHUTDOWN_CAPABILITIES: usize = 32;

pub(super) const RETAINED_CHILD_CLEANUP_MESSAGE: &str = "Original helper cleanup is still retained or quarantined outside the session inventory; termination was not requested. Wait for exact cleanup, or resolve retained ownership diagnostics before retrying.";
pub(super) const LOCAL_STARTUP_CLEANUP_MESSAGE: &str = "A failed native start still owns cleanup. Try that conversation again or close it before shutdown or upgrade.";

/// Why the shared model cannot be served.
///
/// Reported rather than answered with an empty model: an empty model is a
/// meaningful answer - no window has seeded the registry yet - and a window
/// that believed it would offer to donate its state over and over.
fn missing_registry() -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::Internal,
        crate::workspace_model::REGISTRY_UNAVAILABLE,
        false,
    )
}

fn model_unavailable(error: String) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::Internal, error, false)
}

pub(crate) type ClientId = u64;

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Eq, PartialEq)]
enum ReopeningModelWatch {
    Offered,
    Accepted,
    Observing,
}
/// Leaf-locked handle to the host's upgrade handoff store, shared between
/// `HostLock` and `HostState` so recovery/evidence lookups and retirement never
/// serialize on `HostMutex<HostState>`.
#[derive(Clone, Default)]
pub(in crate::host) struct SharedUpgradeEvidence(
    Arc<std::sync::RwLock<Option<Arc<crate::upgrade::handoff::Store>>>>,
);

impl SharedUpgradeEvidence {
    pub(in crate::host) fn get(&self) -> Option<Arc<crate::upgrade::handoff::Store>> {
        self.0.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub(in crate::host) fn replace(&self, store: Option<Arc<crate::upgrade::handoff::Store>>) {
        *self.0.write().unwrap_or_else(|p| p.into_inner()) = store;
    }
}

/// Leaf-locked map of conversations whose attached windows currently hold
/// follow-ups written by the person, shared between [`HostLock`] and
/// [`HostState`] so courier checks, schedule gating, and steady-state yield
/// maintenance do not serialize on `HostMutex<HostState>`.
///
/// Lock order: `HostMutex<HostState>` -> `SharedHeldFollowups`. Never acquire
/// `HostMutex<HostState>` while holding this lock.
#[derive(Clone)]
pub(in crate::host) struct SharedHeldFollowups(Arc<super::lock::LeafMutex<HeldFollowups>>);

#[derive(Default)]
struct HeldFollowups {
    holders: BTreeMap<TerminalId, BTreeSet<ClientId>>,
    /// The conversations no window may hold anything for now, whose follow-ups
    /// are still on their way.
    coming: BTreeMap<TerminalId, Coming>,
    /// The conversations windows held follow-ups for as they went away, by
    /// closing or losing their connection. A window keeps them, and sends them
    /// once it is back. For each, the newest connection there was as it left:
    /// only a newer one can be that window again.
    away: BTreeMap<TerminalId, Vec<ClientId>>,
}

struct Coming {
    until: Instant,
    /// Whether the conversation moved here with them, so that its windows have
    /// yet to say again that they hold them.
    moved: bool,
}

/// What a person has lined up in their windows for one conversation. What the
/// daemon itself holds mail back with is none of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::host) enum LinedUp {
    No,
    Held,
    /// The window that held it went away with it, and may come back.
    Away,
    /// No window holds it now, but it may arrive for this much longer.
    Coming(Duration),
}

impl HeldFollowups {
    fn comes(&mut self, chat_id: TerminalId, within: Duration, moved: bool) {
        let now = Instant::now();
        self.coming.retain(|_, coming| coming.until > now);
        let until = now + within;
        self.coming.insert(chat_id, Coming { until, moved });
    }

    /// `client` holds, sends or lets go of what a person wrote for `chat_id`.
    /// Where it can be a window that went away, that one is back.
    fn came_back(&mut self, chat_id: TerminalId, client: ClientId) {
        let Some(away) = self.away.get_mut(&chat_id) else {
            return;
        };
        let Some(at) = away.iter().position(|newest| *newest < client) else {
            return;
        };
        away.remove(at);
        for newest in away.iter_mut() {
            // It is one window, so another that left is still to come back.
            *newest = client.max(*newest);
        }
        if away.is_empty() {
            self.away.remove(&chat_id);
        }
        // What it says from now on is not what it held before a move.
        self.coming.remove(&chat_id);
    }
}

impl SharedHeldFollowups {
    /// How soon after a window lets go of follow-ups the prompt with them
    /// arrives, which it can send just after.
    const SENDING: Duration = Duration::from_secs(1);

    pub(in crate::host) fn new(leaf_watch: Arc<super::lock::LeafWatchSet>) -> Self {
        Self(Arc::new(super::lock::LeafMutex::watched(
            "held_followups",
            super::lock::rank::HELD_FOLLOWUPS,
            leaf_watch,
            HeldFollowups::default(),
        )))
    }

    pub(in crate::host) fn is_held(&self, chat_id: TerminalId) -> bool {
        self.0.lock().holders.contains_key(&chat_id)
    }

    pub(in crate::host) fn has_client(&self, client: ClientId) -> bool {
        self.0
            .lock()
            .holders
            .values()
            .any(|holders| holders.contains(&client))
    }

    pub(in crate::host) fn held_chats(&self) -> Vec<TerminalId> {
        self.0.lock().holders.keys().copied().collect()
    }

    pub(in crate::host) fn lined_up(&self, chat_id: TerminalId) -> LinedUp {
        let held = self.0.lock();
        if held.holders.get(&chat_id).is_some_and(|holders| {
            holders
                .iter()
                .any(|client| *client != super::agent_execution::EXECUTION_CLIENT)
        }) {
            return LinedUp::Held;
        }
        if held.away.contains_key(&chat_id) {
            return LinedUp::Away;
        }
        held.coming
            .get(&chat_id)
            .map(|coming| coming.until.saturating_duration_since(Instant::now()))
            .filter(|left| !left.is_zero())
            .map_or(LinedUp::No, LinedUp::Coming)
    }

    /// The conversation goes on in `chat_id`, whose windows say `within` that
    /// they hold the follow-ups they held before.
    pub(in crate::host) fn expect(&self, chat_id: TerminalId, within: Duration) {
        self.0.lock().comes(chat_id, within, true);
    }

    /// Whether a window that says now that it holds follow-ups for `chat_id`
    /// can mean those it held before the conversation moved there.
    pub(in crate::host) fn expects(&self, chat_id: TerminalId) -> bool {
        self.0
            .lock()
            .coming
            .get(&chat_id)
            .is_some_and(|coming| coming.moved && coming.until > Instant::now())
    }

    /// The conversation in `from` goes on in `to`, and so does what a window
    /// went away with or is just sending, unless `to` expects more already.
    pub(in crate::host) fn carry_over(&self, from: TerminalId, to: TerminalId) {
        let mut map = self.0.lock();
        if let Some(away) = map.away.remove(&from) {
            map.away.entry(to).or_default().extend(away);
        }
        if let Some(coming) = map.coming.remove(&from) {
            map.coming.entry(to).or_insert(coming);
        }
    }

    /// `client` gave the conversation a message the person wrote.
    pub(in crate::host) fn sent(&self, chat_id: TerminalId, client: ClientId) {
        self.0.lock().came_back(chat_id, client);
    }

    /// The conversation was closed for good, so no window holds anything for
    /// it any more, nor comes back with it.
    pub(in crate::host) fn closed(&self, chat_id: TerminalId) {
        let mut map = self.0.lock();
        map.away.remove(&chat_id);
        map.coming.remove(&chat_id);
        if let Some(holders) = map.holders.get_mut(&chat_id) {
            holders.retain(|client| *client == super::agent_execution::EXECUTION_CLIENT);
            if holders.is_empty() {
                map.holders.remove(&chat_id);
            }
        }
    }

    pub(in crate::host) fn set_held(
        &self,
        chat_id: TerminalId,
        client: ClientId,
        held: bool,
    ) -> bool {
        let mut map = self.0.lock();
        let person = client != super::agent_execution::EXECUTION_CLIENT;
        if held {
            if person {
                map.came_back(chat_id, client);
            }
            return map.holders.entry(chat_id).or_default().insert(client);
        }
        let Some(holders) = map.holders.get_mut(&chat_id) else {
            return false;
        };
        let released = holders.remove(&client);
        if holders.is_empty() {
            map.holders.remove(&chat_id);
        }
        if released && person {
            map.comes(chat_id, Self::SENDING, false);
        }
        released
    }

    /// `client` is gone, and `newest` is the newest one there is. Returns
    /// whether it held anything.
    pub(in crate::host) fn release_client(&self, client: ClientId, newest: ClientId) -> bool {
        let mut map = self.0.lock();
        let mut released = Vec::new();
        map.holders.retain(|chat_id, holders| {
            if holders.remove(&client) {
                released.push(*chat_id);
            }
            !holders.is_empty()
        });
        let any = !released.is_empty();
        for chat_id in released {
            map.away
                .entry(chat_id)
                .or_default()
                .push(newest.max(client));
        }
        any
    }

    #[cfg(test)]
    pub(in crate::host) fn clear_chat(&self, chat_id: TerminalId) {
        let mut map = self.0.lock();
        map.holders.remove(&chat_id);
        map.coming.remove(&chat_id);
        map.away.remove(&chat_id);
    }
}

/// Atomic lifecycle and startup-status state shared between [`HostLock`] and
/// [`HostState`] so request-admission gates (`ensure_open`,
/// `ensure_control_open`, `ensure_terminal_close_open`,
/// `recovery_admission::admit`), status probes (`StartupState`, `DaemonStatus`),
/// and background workers checking shutdown/readiness never serialize on
/// `HostMutex<HostState>`.
#[derive(Clone)]
pub(in crate::host) struct SharedLifecycle(Arc<SharedLifecycleInner>);

struct SharedLifecycleInner {
    flags: AtomicU16,
    /// `u16::MAX` means `None`; `0..=255` means `Some(failed_attempts as u8)`.
    ordinary_exit_cleanup_failure: AtomicU16,
    startup_custody_count: AtomicU64,
    /// Originals held one by one; see [`StartupCustody::hold`].
    held_originals: AtomicU64,
    #[cfg(target_os = "macos")]
    /// `u64::MAX` means `None`; otherwise `Some(promotions.len() as u64)`.
    parked_update_promotions: AtomicU64,
    startup_recovery: Mutex<Option<String>>,
    shutdown_waiting: Mutex<Option<String>>,
    taking_up: TakingUp,
}

impl Default for SharedLifecycle {
    fn default() -> Self {
        Self(Arc::new(SharedLifecycleInner {
            flags: AtomicU16::new(0),
            ordinary_exit_cleanup_failure: AtomicU16::new(u16::MAX),
            startup_custody_count: AtomicU64::new(0),
            held_originals: AtomicU64::new(0),
            #[cfg(target_os = "macos")]
            parked_update_promotions: AtomicU64::new(u64::MAX),
            startup_recovery: Mutex::new(None),
            shutdown_waiting: Mutex::new(None),
            taking_up: TakingUp::default(),
        }))
    }
}

/// Point-in-time snapshot of [`SharedLifecycle`] flags loaded in a single
/// atomic read.
#[derive(Clone, Copy, Default)]
pub(in crate::host) struct LifecycleSnapshot(u16);

impl LifecycleSnapshot {
    const SHUTTING_DOWN: u16 = 1 << 0;
    const ORDINARY_EXIT_CONTROL_PENDING: u16 = 1 << 1;
    const ORDINARY_EXIT_CLEANUP_PENDING: u16 = 1 << 2;
    const ORDINARY_EXIT_CLEANUP_FAILED: u16 = 1 << 3;
    const ORDINARY_EXIT_REGISTRATION_CLOSED: u16 = 1 << 4;
    const SHUTDOWN_REQUESTED: u16 = 1 << 5;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    const PUBLISHING_STARTUP: u16 = 1 << 6;
    const HAS_STARTUP_RECOVERY: u16 = 1 << 7;
    #[cfg(target_os = "macos")]
    const HAS_PARKED_UPDATE: u16 = 1 << 8;

    pub(in crate::host) fn shutting_down(self) -> bool {
        self.0 & Self::SHUTTING_DOWN != 0
    }

    pub(in crate::host) fn shutdown_requested(self) -> bool {
        self.0 & Self::SHUTDOWN_REQUESTED != 0
    }

    pub(in crate::host) fn ordinary_exit_admitted(self) -> bool {
        self.0 & (Self::ORDINARY_EXIT_CONTROL_PENDING | Self::ORDINARY_EXIT_CLEANUP_PENDING) != 0
    }

    pub(in crate::host) fn ordinary_exit_cleanup_pending(self) -> bool {
        self.0 & Self::ORDINARY_EXIT_CLEANUP_PENDING != 0
    }

    pub(in crate::host) fn ordinary_exit_cleanup_failed(self) -> bool {
        self.0 & Self::ORDINARY_EXIT_CLEANUP_FAILED != 0
    }

    pub(in crate::host) fn ordinary_exit_registration_closed(self) -> bool {
        self.0 & Self::ORDINARY_EXIT_REGISTRATION_CLOSED != 0
    }

    pub(in crate::host) fn terminal_close_admission_open(self) -> bool {
        !self.ordinary_exit_registration_closed()
            && (!self.shutting_down() || self.ordinary_exit_cleanup_pending())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(in crate::host) fn publishing_startup(self) -> bool {
        self.0 & Self::PUBLISHING_STARTUP != 0
    }

    #[cfg(target_os = "macos")]
    pub(in crate::host) fn has_parked_update(self) -> bool {
        self.0 & Self::HAS_PARKED_UPDATE != 0
    }
}

impl SharedLifecycle {
    pub(in crate::host) fn snapshot(&self) -> LifecycleSnapshot {
        LifecycleSnapshot(self.0.flags.load(Ordering::Acquire))
    }

    pub(in crate::host) fn shutting_down(&self) -> bool {
        self.snapshot().shutting_down()
    }

    pub(in crate::host) fn shutdown_requested(&self) -> bool {
        self.snapshot().shutdown_requested()
    }

    fn set_flag(&self, bit: u16, value: bool) {
        if value {
            self.0.flags.fetch_or(bit, Ordering::AcqRel);
        } else {
            self.0.flags.fetch_and(!bit, Ordering::AcqRel);
        }
    }

    pub(in crate::host) fn set_shutting_down(&self, value: bool) {
        self.set_flag(LifecycleSnapshot::SHUTTING_DOWN, value);
    }

    pub(in crate::host) fn set_shutdown_requested(&self, value: bool) {
        self.set_flag(LifecycleSnapshot::SHUTDOWN_REQUESTED, value);
    }

    pub(in crate::host) fn begin_ordinary_exit_control(&self) {
        self.0.flags.fetch_or(
            LifecycleSnapshot::ORDINARY_EXIT_CONTROL_PENDING
                | LifecycleSnapshot::SHUTTING_DOWN
                | LifecycleSnapshot::SHUTDOWN_REQUESTED,
            Ordering::AcqRel,
        );
    }

    pub(in crate::host) fn begin_ordinary_exit_cleanup(&self) {
        let _ = self
            .0
            .flags
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| {
                Some(
                    (v & !LifecycleSnapshot::ORDINARY_EXIT_CONTROL_PENDING)
                        | LifecycleSnapshot::ORDINARY_EXIT_CLEANUP_PENDING
                        | LifecycleSnapshot::SHUTTING_DOWN
                        | LifecycleSnapshot::SHUTDOWN_REQUESTED,
                )
            });
    }

    pub(in crate::host) fn clear_shutdown_and_request(&self) {
        self.0.flags.fetch_and(
            !(LifecycleSnapshot::SHUTTING_DOWN | LifecycleSnapshot::SHUTDOWN_REQUESTED),
            Ordering::AcqRel,
        );
    }

    pub(in crate::host) fn set_ordinary_exit_cleanup_failure(&self, failed_attempts: Option<u8>) {
        self.0.ordinary_exit_cleanup_failure.store(
            failed_attempts.map_or(u16::MAX, u16::from),
            Ordering::Release,
        );
        self.set_flag(
            LifecycleSnapshot::ORDINARY_EXIT_CLEANUP_FAILED,
            failed_attempts.is_some(),
        );
    }

    pub(in crate::host) fn ordinary_exit_cleanup_failure(&self) -> Option<u8> {
        let raw = self.0.ordinary_exit_cleanup_failure.load(Ordering::Acquire);
        (raw != u16::MAX).then_some(raw as u8)
    }

    pub(in crate::host) fn shutdown_state(&self) -> crate::terminal_ipc::ShutdownState {
        use crate::terminal_ipc::ShutdownState;

        match self.ordinary_exit_cleanup_failure() {
            Some(failed_attempts) => ShutdownState::CleanupFailed { failed_attempts },
            None if self.shutting_down() => ShutdownState::Draining,
            None => ShutdownState::Running,
        }
    }

    pub(in crate::host) fn set_shutdown_waiting(&self, waiting: Option<String>) {
        *self
            .0
            .shutdown_waiting
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = waiting;
    }

    pub(in crate::host) fn shutdown_waiting(&self) -> Option<String> {
        self.0
            .shutdown_waiting
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub(in crate::host) fn close_ordinary_exit_registration(&self) {
        self.set_flag(LifecycleSnapshot::ORDINARY_EXIT_REGISTRATION_CLOSED, true);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(in crate::host) fn publishing_startup(&self) -> bool {
        self.snapshot().publishing_startup()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(in crate::host) fn set_publishing_startup(&self, value: bool) {
        self.set_flag(LifecycleSnapshot::PUBLISHING_STARTUP, value);
        #[cfg(target_os = "macos")]
        if !value {
            super::chat::capacity::provider_retirement::wake();
        }
    }

    #[cfg(target_os = "macos")]
    pub(in crate::host) fn has_parked_update(&self) -> bool {
        self.snapshot().has_parked_update()
    }

    #[cfg(target_os = "macos")]
    pub(in crate::host) fn set_parked_update_promotions(&self, promotions: Option<u64>) {
        self.0
            .parked_update_promotions
            .store(promotions.unwrap_or(u64::MAX), Ordering::Release);
        self.set_flag(LifecycleSnapshot::HAS_PARKED_UPDATE, promotions.is_some());
        if promotions.is_none() {
            super::chat::capacity::provider_retirement::wake();
        }
    }

    fn set_startup_custody_count(&self, awaiting: u64, held: u64) {
        // Raised before the wait it replaces ends, so no reader sees neither.
        self.0.held_originals.store(held, Ordering::Release);
        self.0
            .startup_custody_count
            .store(awaiting, Ordering::Release);
    }

    /// Whether single originals are held while the daemon is otherwise ready.
    pub(in crate::host) fn holds_originals(&self) -> bool {
        self.0.held_originals.load(Ordering::Acquire) != 0
    }

    fn set_startup_recovery(&self, message: String) {
        let mut recovery = self
            .0
            .startup_recovery
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if recovery.is_none() {
            *recovery = Some(message);
            self.set_flag(LifecycleSnapshot::HAS_STARTUP_RECOVERY, true);
        }
    }

    /// How far a start that already answers clients has come with the sessions
    /// it takes up.
    pub(in crate::host) fn taking_up(&self) -> &TakingUp {
        &self.0.taking_up
    }

    pub(in crate::host) fn startup_state(&self) -> StartupState {
        let state = self.startup_state_before_publication();
        if !matches!(state, StartupState::Retained { .. })
            && let Some(awaiting) = self.taking_up().awaiting()
        {
            return StartupState::Restoring { awaiting };
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self.publishing_startup() && state == StartupState::Ready {
            return StartupState::Restoring { awaiting: 0 };
        }
        state
    }

    /// [`Self::startup_state`], as clients are told it. "Ready" says there that
    /// the services were tried too, so that whoever judges this version can ask
    /// what it goes without. They start with every session settled, and go by
    /// that.
    pub(in crate::host) fn startup_state_for_clients(&self) -> StartupState {
        match self.startup_state() {
            StartupState::Ready if !self.taking_up().is_open() => {
                StartupState::Restoring { awaiting: 0 }
            }
            state => state,
        }
    }

    pub(in crate::host) fn startup_state_before_publication(&self) -> StartupState {
        #[cfg(debug_assertions)]
        if let Some(held) = self.fixture_recovery() {
            return held.state();
        }
        self.startup_ownership_state()
    }

    /// The startup recovery that a development fixture has this daemon report
    /// once it has started. The start itself doesn't go by it.
    #[cfg(debug_assertions)]
    fn fixture_recovery(&self) -> Option<super::fixture_startup_recovery::Held> {
        super::fixture_startup_recovery::held().filter(|_| self.taking_up().is_open())
    }

    pub(in crate::host) fn startup_ready_from_state(&self) -> bool {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self.publishing_startup() {
            return false;
        }
        self.taking_up().awaiting().is_none()
            && self.startup_ownership_state() == StartupState::Ready
    }

    pub(in crate::host) fn startup_ownership_state(&self) -> StartupState {
        let flags = self.snapshot();
        #[cfg(target_os = "macos")]
        if flags.has_parked_update() {
            let awaiting = self.0.parked_update_promotions.load(Ordering::Acquire);
            if awaiting != u64::MAX {
                return StartupState::Restoring { awaiting };
            }
        }
        if flags.0 & LifecycleSnapshot::HAS_STARTUP_RECOVERY != 0
            && let Some(detail) = self
                .0
                .startup_recovery
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
        {
            return StartupState::Retained {
                detail: detail.clone(),
            };
        }
        let awaiting = self.0.startup_custody_count.load(Ordering::Acquire);
        if awaiting == 0 {
            StartupState::Ready
        } else {
            StartupState::Restoring { awaiting }
        }
    }
}

/// Startup custody set that mirrors its element count into [`SharedLifecycle`]
/// on every mutation so status and admission checks never lock `HostState`.
pub(super) struct StartupCustody {
    ids: BTreeSet<TerminalId>,
    /// Why each original whose restore failed by itself is held. Startup
    /// waits for none of them, and each is held until it is closed or its
    /// publication succeeds on a retry.
    held: BTreeMap<TerminalId, String>,
    /// Retained agents whose console could not reconnect, by the ID the
    /// console and its conversation share. Each is held until it is adopted
    /// again or proved closed.
    agents: BTreeMap<TerminalId, HeldAgent>,
    lifecycle: SharedLifecycle,
}

/// A retained agent whose provider still runs, but whose console could not
/// reconnect to it. Its accepted work is the provider's to finish, so the
/// evidence of what it owns outlives the failed attachment.
#[derive(Debug, Clone)]
pub(super) struct HeldAgent {
    pub agent: Option<crate::model::AgentId>,
    /// What its pane was called when the console failed.
    pub title: Option<String>,
    pub reason: String,
    /// The helper that owns its provider. While it runs, the agent keeps its
    /// place under the chat limit.
    pub helper: crate::daemon::holder_registry::Process,
    /// Every descriptor the helper authenticated for its conversation.
    pub sources: Vec<crate::chat::Session>,
    /// The runs its helper says it owns, or `None` when it could not be asked.
    pub runs: Option<Vec<crate::model::RunId>>,
}

impl HeldAgent {
    /// Takes the newer failure, keeping what an earlier one established.
    fn supersede(&mut self, newer: Self) {
        self.reason = newer.reason;
        self.helper = newer.helper;
        self.agent = newer.agent.or(self.agent);
        self.title = newer.title.or(self.title.take());
        for source in newer.sources {
            if !self.sources.contains(&source) {
                self.sources.push(source);
            }
        }
        if let Some(newer) = newer.runs {
            let runs = self.runs.get_or_insert_default();
            for run in newer {
                if !runs.contains(&run) {
                    runs.push(run);
                }
            }
        }
    }
}

/// One original held by itself, and what ends its hold.
#[derive(Clone, Copy)]
pub(super) enum Hold<'a> {
    Terminal { id: TerminalId, reason: &'a str },
    Agent(&'a HeldAgent),
}

impl StartupCustody {
    fn new(lifecycle: SharedLifecycle) -> Self {
        Self {
            ids: BTreeSet::new(),
            held: BTreeMap::new(),
            agents: BTreeMap::new(),
            lifecycle,
        }
    }

    pub(super) fn insert(&mut self, id: TerminalId) -> bool {
        let inserted = self.ids.insert(id);
        if inserted {
            self.publish_counts();
        }
        inserted
    }

    pub(super) fn remove(&mut self, id: &TerminalId) -> bool {
        let removed = self.ids.remove(id) | self.held.remove(id).is_some();
        if removed {
            self.publish_counts();
        }
        removed
    }

    /// Holds `id` alone, keeping the first reason it was held for.
    fn hold(&mut self, id: TerminalId, reason: String) {
        self.held.entry(id).or_insert(reason);
        self.publish_counts();
    }

    fn hold_agent(&mut self, id: TerminalId, held: HeldAgent) {
        match self.agents.entry(id) {
            Entry::Occupied(mut entry) => entry.get_mut().supersede(held),
            Entry::Vacant(entry) => {
                entry.insert(held);
            }
        }
        self.publish_counts();
    }

    fn release_agent(&mut self, id: TerminalId) -> bool {
        let released = self.agents.remove(&id).is_some();
        if released {
            self.publish_counts();
        }
        released
    }

    fn publish_counts(&self) {
        self.lifecycle.set_startup_custody_count(
            self.awaiting() as u64,
            (self.held.len() + self.agents.len()) as u64,
        );
    }

    /// Ends the hold on `id` as its record leaves. One whose outcome is still
    /// unknown stays held until its worker is proved closed.
    fn retire(&mut self, id: &TerminalId) {
        if !self.ids.contains(id) && self.held.remove(id).is_some() {
            self.publish_counts();
        }
    }

    /// Originals whose outcome startup itself still waits for.
    fn awaiting(&self) -> usize {
        self.ids
            .iter()
            .filter(|id| !self.held.contains_key(id))
            .count()
    }

    pub(super) fn contains(&self, id: &TerminalId) -> bool {
        self.ids.contains(id)
    }

    /// Whether `id` is held individually after its own restore failed.
    pub(super) fn holds_original(&self, id: &TerminalId) -> bool {
        self.held.contains_key(id)
    }

    /// Whether `id` is the console or paired terminal of a held agent whose
    /// provider still runs in its helper.
    pub(super) fn holds_agent_terminal(&self, id: &TerminalId) -> bool {
        self.agents.contains_key(id)
            || self.agents.values().any(|held| {
                held.sources.iter().any(|source| {
                    source.id == *id
                        || source
                            .terminal
                            .as_ref()
                            .is_some_and(|terminal| terminal.id == *id)
                })
            })
    }

    /// Whether startup custody, an individual original hold, or a held agent
    /// protects `id` from automatic retirement or pane deletion.
    pub(super) fn protects_terminal(&self, id: &TerminalId) -> bool {
        self.contains(id) || self.holds_original(id) || self.holds_agent_terminal(id)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &TerminalId> {
        self.ids.iter()
    }
}

/// Leaf-locked device identity shared between [`HostLock`] and [`HostState`] so
/// client handshakes never acquire `HostMutex<HostState>` just to read it.
#[derive(Clone)]
pub(in crate::host) struct SharedDeviceId(
    Arc<super::lock::LeafMutex<Option<crate::device::DeviceId>>>,
);

impl SharedDeviceId {
    pub(in crate::host) fn new(leaf_watch: Arc<super::lock::LeafWatchSet>) -> Self {
        Self(Arc::new(super::lock::LeafMutex::watched(
            "device_id",
            super::lock::rank::LEAF,
            leaf_watch,
            None,
        )))
    }

    pub(in crate::host) fn get(&self) -> Option<crate::device::DeviceId> {
        *self.0.lock()
    }

    pub(in crate::host) fn set(&self, device_id: Option<crate::device::DeviceId>) {
        *self.0.lock() = device_id;
    }
}

/// Leaf-locked wakeup sender for the background history-reader retirement
/// worker, shared between [`HostLock`] and [`HostState`] so callers never
/// acquire `HostMutex<HostState>` merely to nudge history retirement.
#[derive(Clone)]
pub(in crate::host) struct SharedHistoryRetirement(
    Arc<super::lock::LeafMutex<Option<std::sync::mpsc::SyncSender<()>>>>,
);

impl SharedHistoryRetirement {
    pub(in crate::host) fn new(leaf_watch: Arc<super::lock::LeafWatchSet>) -> Self {
        Self(Arc::new(super::lock::LeafMutex::watched(
            "history_retirement",
            super::lock::rank::LEAF,
            leaf_watch,
            None,
        )))
    }

    pub(in crate::host) fn set(&self, sender: Option<std::sync::mpsc::SyncSender<()>>) {
        *self.0.lock() = sender;
    }

    pub(in crate::host) fn recheck(&self) {
        if let Some(worker) = self.0.lock().as_ref() {
            let _ = worker.try_send(());
        }
    }
}

/// Leaf-locked map of pending Codex shared-server binding previews shared
/// between [`HostLock`] and [`HostState`] so conversation preview/selection
/// RPCs never serialize on `HostMutex<HostState>`.
///
/// Lock order: `HostMutex<HostState>` -> `SharedChatBindings`. Never acquire
/// `HostMutex<HostState>` while holding this lock.
#[derive(Clone)]
pub(in crate::host) struct SharedChatBindings(
    Arc<super::lock::LeafMutex<BTreeMap<TerminalId, super::chat::PendingBinding>>>,
);

impl SharedChatBindings {
    pub(in crate::host) fn new(leaf_watch: Arc<super::lock::LeafWatchSet>) -> Self {
        Self(Arc::new(super::lock::LeafMutex::watched(
            "chat_bindings",
            super::lock::rank::LEAF,
            leaf_watch,
            BTreeMap::new(),
        )))
    }

    pub(in crate::host) fn insert_bounded(
        &self,
        id: TerminalId,
        binding: super::chat::PendingBinding,
        now: Instant,
        limit: usize,
    ) -> bool {
        let mut bindings = self.0.lock();
        bindings.retain(|_, existing| existing.is_live(now));
        if bindings.len() >= limit && !bindings.contains_key(&id) {
            return false;
        }
        bindings.insert(id, binding);
        true
    }

    pub(in crate::host) fn take_matching(
        &self,
        id: TerminalId,
        token: &str,
    ) -> Option<super::chat::PendingBinding> {
        let mut bindings = self.0.lock();
        let matched = bindings
            .get(&id)
            .is_some_and(|binding| binding.matches_token(token));
        matched.then(|| bindings.remove(&id)).flatten()
    }

    pub(in crate::host) fn contains_key(&self, id: &TerminalId) -> bool {
        self.0.lock().contains_key(id)
    }

    pub(in crate::host) fn is_empty(&self) -> bool {
        self.0.lock().is_empty()
    }

    pub(in crate::host) fn working_directories(&self) -> Vec<PathBuf> {
        self.0
            .lock()
            .values()
            .map(|binding| binding.working_directory().to_owned())
            .collect()
    }
}

pub(in crate::host) type ExecutionStartup = (
    crate::agent_execution::HostedSession,
    Arc<crate::chat::protocol::ExecutionContext>,
);

/// Leaf-locked map of in-flight and unconfirmed agent execution startup
/// cleanup owners shared between [`HostLock`] and [`HostState`] so agent
/// dispatch, close, Codex reconnect, and lost-execution checks never
/// serialize on `HostMutex<HostState>`.
///
/// Lock order: `HostMutex<HostState>` -> `SharedExecutionStartups`. Never
/// acquire `HostMutex<HostState>` while holding this lock.
#[derive(Clone)]
pub(in crate::host) struct SharedExecutionStartups(
    Arc<super::lock::LeafMutex<BTreeMap<crate::model::AgentId, ExecutionStartup>>>,
);

impl SharedExecutionStartups {
    pub(in crate::host) fn new(leaf_watch: Arc<super::lock::LeafWatchSet>) -> Self {
        Self(Arc::new(super::lock::LeafMutex::watched(
            "execution_startups",
            super::lock::rank::LEAF,
            leaf_watch,
            BTreeMap::new(),
        )))
    }

    pub(in crate::host) fn insert(&self, agent: crate::model::AgentId, entry: ExecutionStartup) {
        self.0.lock().insert(agent, entry);
    }

    pub(in crate::host) fn get(&self, agent: &crate::model::AgentId) -> Option<ExecutionStartup> {
        self.0.lock().get(agent).cloned()
    }

    pub(in crate::host) fn contains_key(&self, agent: &crate::model::AgentId) -> bool {
        self.0.lock().contains_key(agent)
    }

    pub(in crate::host) fn remove(
        &self,
        agent: &crate::model::AgentId,
    ) -> Option<ExecutionStartup> {
        self.0.lock().remove(agent)
    }

    pub(in crate::host) fn is_empty(&self) -> bool {
        self.0.lock().is_empty()
    }

    pub(in crate::host) fn sessions(&self) -> Vec<crate::agent_execution::HostedSession> {
        self.0
            .lock()
            .values()
            .map(|(session, _)| session.clone())
            .collect()
    }

    pub(in crate::host) fn find_map<T>(
        &self,
        mut f: impl FnMut((&crate::model::AgentId, &ExecutionStartup)) -> Option<T>,
    ) -> Option<T> {
        self.0.lock().iter().find_map(&mut f)
    }
}

/// Leaf-locked map of terminal hook proofs shared between [`HostLock`] and
/// [`HostState`] so agent hook callbacks and hooked-terminal queries never
/// serialize on `HostMutex<HostState>`.
///
/// Lock order: `HostMutex<HostState>` -> `SharedTerminalHooks`. Never acquire
/// `HostMutex<HostState>` or `SharedPresentation` while holding this lock.
#[derive(Clone)]
pub(in crate::host) struct SharedTerminalHooks(
    Arc<
        super::lock::LeafMutex<
            BTreeMap<TerminalId, super::agent_execution::mailbox::TerminalHookProof>,
        >,
    >,
);

impl SharedTerminalHooks {
    pub(in crate::host) fn new(leaf_watch: Arc<super::lock::LeafWatchSet>) -> Self {
        Self(Arc::new(super::lock::LeafMutex::watched(
            "terminal_hooks",
            super::lock::rank::LEAF,
            leaf_watch,
            BTreeMap::new(),
        )))
    }

    pub(in crate::host) fn get(
        &self,
        id: TerminalId,
    ) -> Option<super::agent_execution::mailbox::TerminalHookProof> {
        self.0.lock().get(&id).copied()
    }

    pub(in crate::host) fn insert(
        &self,
        id: TerminalId,
        proof: super::agent_execution::mailbox::TerminalHookProof,
    ) {
        self.0.lock().insert(id, proof);
    }

    pub(in crate::host) fn snapshot(
        &self,
    ) -> Vec<(
        TerminalId,
        super::agent_execution::mailbox::TerminalHookProof,
    )> {
        self.0
            .lock()
            .iter()
            .map(|(&id, &proof)| (id, proof))
            .collect()
    }

    /// Removes `id` only if its stored proof still equals `expected`, so a
    /// concurrent fresh hook proof is never discarded.
    pub(in crate::host) fn remove_if_matching(
        &self,
        id: TerminalId,
        expected: super::agent_execution::mailbox::TerminalHookProof,
    ) {
        let mut hooks = self.0.lock();
        if hooks.get(&id).copied() == Some(expected) {
            hooks.remove(&id);
        }
    }
}

fn announce_model_edit_parts(
    watchers: &watchers::SharedWatchers,
    history_retirement: &SharedHistoryRetirement,
    services: &services::ServiceHandles,
    origin: ClientId,
    sequence: u64,
    edit: &ModelEdit,
    effects: &crate::workspace_model::delta::EditEffects,
) {
    watchers.mobile_sessions_changed();
    if !effects.views.is_empty() || !effects.agents.is_empty() || !effects.removed_agents.is_empty()
    {
        history_retirement.recheck();
    }
    // A pane opened, closed or handed over, or a session ended: who may
    // drive which browser pane is read again, off this lock.
    if let Some(bridge) = services.browser_cdp()
        && (effects.browser_agents.is_some()
            || !effects.views.is_empty()
            || !effects.agents.is_empty()
            || !effects.removed_agents.is_empty())
    {
        bridge.owners_changed();
    }
    if let Some(work) = services.work()
        && !(effects.projects.is_empty() && effects.removed_projects.is_empty())
    {
        work.projects_changed();
    }
    let edit = edit.committed();
    watchers.publish_model_edit(origin, sequence, edit.as_ref(), effects);
    if let Some(titles) = services.channel_titles() {
        for view in &effects.views {
            if let crate::workspace_model::views::Scope::Channel(id) = view.scope
                && view.after.is_some()
            {
                titles.offer(super::workspace::titles::Target::Channel(id));
            }
        }
        // Clearing a name may reveal the automatic title, which the
        // titler stops refreshing while a name shows.
        if let ModelEdit::RetitleChannel { id, title }
        | ModelEdit::AgentRetitleChannel { id, title } = edit.as_ref()
            && title.is_empty()
        {
            titles.offer(super::workspace::titles::Target::Channel(*id));
        }
    }
    if !effects.views.is_empty()
        && let Some(metadata) = services.terminal_metadata()
    {
        // A terminal can report a resume hint or transcript path before a
        // window inserts or seeds its pane into the shared view; re-offer any
        // newly placed terminal pane so the live record catches up.
        match edit.as_ref() {
            ModelEdit::ChangeView {
                change:
                    crate::workspace_model::views::Change::Insert { pane, .. }
                    | crate::workspace_model::views::Change::InsertIfEmpty { pane }
                    | crate::workspace_model::views::Change::Update { pane, .. },
                ..
            } => {
                if let crate::model::CardKind::Terminal(session) = &pane.kind {
                    metadata.offer(session.id);
                }
            }
            ModelEdit::SeedView { panes, .. } => {
                for pane in panes {
                    if let crate::model::CardKind::Terminal(session) = &pane.kind {
                        metadata.offer(session.id);
                    }
                }
            }
            _ => {}
        }
    }
}

/// The host handle shared across client workers, chat actors, and services.
///
/// [`Self::state`] carries the global [`HostMutex`](super::lock::HostMutex) for
/// state that coordinates across terminals, clients, and lifecycle phases; see
/// [`super::lock`]. Independent, leaf-locked or immutable subsystems live beside
/// it so callers do not serialize on `HostMutex<HostState>` just to reach them.
pub(crate) struct HostLock {
    state: Arc<super::lock::HostMutex<HostState>>,
    leaf_watch: Arc<super::lock::LeafWatchSet>,
    proof: Arc<HostSessionProof>,
    execution: execution::ExecutionCoordination,
    services: services::ServiceHandles,
    device_stats: super::device_stats::Watch,
    rollouts: Arc<super::agent_execution::Rollouts>,
    phone_watch: Arc<super::notifications::phone_watch::PhoneWatch>,
    mail_posted: Arc<super::model::MailPosted>,
    tally_updates: Arc<tokio::sync::Notify>,
    control_gate: Arc<super::control_gate::ControlGate>,
    account_reservations: super::agent_execution::account_selection::SharedReservations,
    reported_limits: super::agent_execution::account_selection::SharedReportedLimits,
    agent_activity_wake: Arc<super::activity::Wake>,
    agent_observer: Arc<crate::agent::observe::Observer>,
    agent_probes: Arc<super::activity::Probes>,
    account_lifecycle: super::account_lifecycle::Reservations,
    worktree_removals: super::worktree_removal::Reservations,
    worktree_restores: super::worktree_removal::Restores,
    unattended_removals: std::sync::Mutex<crate::process::CancellationToken>,
    finished_worktrees_wake: std::sync::Mutex<Option<Arc<super::wake::Wake>>>,
    native_execution_observations: super::agent_execution::observations::Pending,
    native_actor_outcomes: super::chat::retained_actor::OutcomesBroker,
    exited_queue_archive: super::chat::queue_transfer::SharedArchive,
    codex_listeners: super::chat::SharedCodexListenerRoots,
    upgrade_evidence: SharedUpgradeEvidence,
    peers: super::device_trust::SharedPeers,
    phone_access: super::phone_access::SharedPhoneAccess,
    client_standing: SharedClientStanding,
    exited_queue_transfers: super::chat::queue_transfer::SharedTransfers,
    chat_inventory_transfers: super::chat::inventory::SharedTransfers,
    held_followups: SharedHeldFollowups,
    watchers_state: watchers::SharedWatchers,
    presentation: presentation::SharedPresentation,
    chat_presentation: super::chat::presentation::SharedChatPresentation,
    terminal_hooks: SharedTerminalHooks,
    execution_startups: SharedExecutionStartups,
    chat_bindings: SharedChatBindings,
    history_retirement: SharedHistoryRetirement,
    claude_settings: Arc<super::chat::settings_watch::Watcher>,
    lifecycle: SharedLifecycle,
    device_id: SharedDeviceId,
    turn: Option<DaemonTurn>,
    claim_epoch: uuid::Uuid,
}

impl HostLock {
    pub(crate) fn new(state: HostState) -> Self {
        let leaf_watch = Arc::clone(&state.leaf_watch);
        let proof = Arc::clone(&state.proof);
        let execution = state.execution.clone();
        let services = state.services.clone();
        let device_stats = state.device_stats.clone();
        let rollouts = Arc::clone(&state.rollouts);
        let phone_watch = Arc::clone(&state.phone_watch);
        let mail_posted = Arc::clone(&state.mail_posted);
        let tally_updates = Arc::clone(&state.tally_updates);
        let control_gate = Arc::clone(&state.control_gate);
        let account_reservations = Arc::clone(&state.account_reservations);
        let reported_limits = Arc::clone(&state.reported_limits);
        let agent_activity_wake = Arc::clone(&state.agent_activity_wake);
        let agent_observer = Arc::clone(&state.agent_observer);
        let agent_probes = Arc::clone(&state.agent_probes);
        let account_lifecycle = Arc::clone(&state.account_lifecycle);
        let worktree_removals = Arc::clone(&state.worktree_removals);
        let worktree_restores = state.worktree_restores.clone();
        let native_execution_observations = state.native_execution_observations.clone();
        let native_actor_outcomes = state.native_actor_outcomes.clone();
        let exited_queue_archive = state.exited_queue_archive.clone();
        let codex_listeners = state.codex_listeners.clone();
        let upgrade_evidence = state.upgrade_evidence.clone();
        let peers = state.peers.clone();
        let phone_access = state.phone_access.clone();
        let client_standing = state.client_standing.clone();
        let exited_queue_transfers = state.exited_queue_transfers.clone();
        let chat_inventory_transfers = state.chat_inventory_transfers.clone();
        let held_followups = state.held_followups.clone();
        let watchers_state = state.watchers_state.clone();
        let presentation = state.presentation.clone();
        let chat_presentation = state.chat_presentation.clone();
        let terminal_hooks = state.terminal_hooks.clone();
        let execution_startups = state.execution_startups.clone();
        let chat_bindings = state.chat_bindings.clone();
        let history_retirement = state.history_retirement.clone();
        let claude_settings = Arc::clone(&state.claude_settings);
        let lifecycle = state.lifecycle.clone();
        let device_id = state.device_id.clone();
        let turn = state.turn;
        let claim_epoch = state.claim_epoch;
        Self {
            state: Arc::new(super::lock::HostMutex::new(state)),
            leaf_watch,
            proof,
            execution,
            services,
            device_stats,
            rollouts,
            phone_watch,
            mail_posted,
            tally_updates,
            control_gate,
            account_reservations,
            reported_limits,
            agent_activity_wake,
            agent_observer,
            agent_probes,
            account_lifecycle,
            worktree_removals,
            worktree_restores,
            unattended_removals: Default::default(),
            finished_worktrees_wake: Default::default(),
            native_execution_observations,
            native_actor_outcomes,
            exited_queue_archive,
            codex_listeners,
            upgrade_evidence,
            peers,
            phone_access,
            client_standing,
            exited_queue_transfers,
            chat_inventory_transfers,
            held_followups,
            watchers_state,
            presentation,
            chat_presentation,
            terminal_hooks,
            execution_startups,
            chat_bindings,
            history_retirement,
            claude_settings,
            lifecycle,
            device_id,
            turn,
            claim_epoch,
        }
    }

    pub(crate) fn watch(&self, limit: Duration) -> std::io::Result<super::lock::StallWatch> {
        self.state
            .watch_with_leaves(Some(Arc::clone(&self.leaf_watch)), limit)
    }

    pub(crate) fn lock_contention_snapshot(&self) -> Vec<super::lock::LockContention> {
        let mut stats = vec![self.state.contention()];
        stats.extend(self.leaf_watch.contention_snapshot());
        stats
    }

    pub(crate) fn proof(&self) -> &HostSessionProof {
        &self.proof
    }

    pub(crate) fn proof_arc(&self) -> Arc<HostSessionProof> {
        Arc::clone(&self.proof)
    }

    pub(in crate::host) fn ensure_retention_available(
        &self,
        ids: &[TerminalId],
    ) -> Result<(), ProtocolError> {
        self.presentation.ensure_retention_available(ids)
    }

    pub(in crate::host) fn ensure_view_retention_available(
        &self,
        edit: &ModelEdit,
    ) -> Result<(), ProtocolError> {
        self.presentation.ensure_view_retention_available(edit)
    }

    pub(in crate::host) fn recheck_dropped_window_history(
        &self,
        previous: &crate::notifications::Presence,
    ) {
        self.recheck_dropped_session_ids(&previous.sessions);
    }

    pub(in crate::host) fn recheck_dropped_session_ids(&self, dropped: &[TerminalId]) {
        if dropped.iter().any(|id| {
            self.chat_presentation.is_unsubscribed_history(*id)
                && !self.watchers_state.window_claims_session(*id)
        }) {
            self.history_retirement.recheck();
        }
    }

    pub(in crate::host) fn session_working_directory(&self, id: TerminalId) -> Option<PathBuf> {
        self.presentation
            .working_directory(id)
            .or_else(|| self.chat_presentation.working_directory(id))
    }

    pub(in crate::host) fn execution(&self) -> &execution::ExecutionCoordination {
        &self.execution
    }

    pub(in crate::host) fn lifecycle(&self) -> &SharedLifecycle {
        &self.lifecycle
    }

    pub(in crate::host) fn shutting_down(&self) -> bool {
        self.lifecycle.shutting_down()
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.lifecycle.shutdown_requested()
    }

    pub(in crate::host) fn device_id(&self) -> Option<crate::device::DeviceId> {
        self.device_id.get()
    }

    pub(in crate::host) fn turn(&self) -> Option<DaemonTurn> {
        self.turn
    }

    pub(in crate::host) fn claim_epoch(&self) -> uuid::Uuid {
        self.claim_epoch
    }

    pub(in crate::host) fn run(&self) -> DaemonRun {
        DaemonRun {
            proof: self.proof.as_ref().clone(),
            turn: self.turn,
        }
    }

    #[cfg(test)]
    pub(in crate::host) fn set_device_id(&self, device_id: Option<crate::device::DeviceId>) {
        self.device_id.set(device_id);
    }

    pub(in crate::host) fn services(&self) -> &services::ServiceHandles {
        &self.services
    }

    pub(in crate::host) fn device_stats(&self) -> &super::device_stats::Watch {
        &self.device_stats
    }

    pub(in crate::host) fn rollouts(&self) -> &Arc<super::agent_execution::Rollouts> {
        &self.rollouts
    }

    pub(in crate::host) fn phone_watch(
        &self,
    ) -> &Arc<super::notifications::phone_watch::PhoneWatch> {
        &self.phone_watch
    }

    pub(in crate::host) fn mail_posted(&self) -> &Arc<super::model::MailPosted> {
        &self.mail_posted
    }

    pub(in crate::host) fn tally_updates(&self) -> &Arc<tokio::sync::Notify> {
        &self.tally_updates
    }

    pub(in crate::host) fn control_gate(&self) -> &Arc<super::control_gate::ControlGate> {
        &self.control_gate
    }

    pub(in crate::host) fn account_reservations(
        &self,
    ) -> &super::agent_execution::account_selection::SharedReservations {
        &self.account_reservations
    }

    pub(in crate::host) fn reported_limits(
        &self,
    ) -> &super::agent_execution::account_selection::SharedReportedLimits {
        &self.reported_limits
    }

    pub(in crate::host) fn agent_activity_wake(&self) -> &Arc<super::activity::Wake> {
        &self.agent_activity_wake
    }

    pub(in crate::host) fn agent_observer(&self) -> &Arc<crate::agent::observe::Observer> {
        &self.agent_observer
    }

    pub(in crate::host) fn agent_probes(&self) -> &Arc<super::activity::Probes> {
        &self.agent_probes
    }

    pub(in crate::host) fn account_lifecycle(&self) -> &super::account_lifecycle::Reservations {
        &self.account_lifecycle
    }

    /// Stops the removals nobody asked for, until the next round of them. An
    /// upgrade or shutdown that a removal held up cancels it.
    pub(in crate::host) fn unattended_removals(
        &self,
    ) -> std::sync::MutexGuard<'_, crate::process::CancellationToken> {
        self.unattended_removals
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// Registers or clears the wake handle of the finished-worktrees service.
    pub(in crate::host) fn set_finished_worktrees_wake(
        &self,
        wake: Option<Arc<super::wake::Wake>>,
    ) {
        *self
            .finished_worktrees_wake
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = wake;
    }

    /// Wakes the finished-worktrees service out of its idle wait when the
    /// setting changes. Startup settle and per-item disk rest are unaffected.
    pub(in crate::host) fn wake_finished_worktrees(&self) {
        if let Some(wake) = self
            .finished_worktrees_wake
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            wake.notify();
        }
    }

    pub(in crate::host) fn worktree_removals(&self) -> &super::worktree_removal::Reservations {
        &self.worktree_removals
    }

    pub(in crate::host) fn worktree_restores(&self) -> &super::worktree_removal::Restores {
        &self.worktree_restores
    }

    pub(in crate::host) fn native_execution_observations(
        &self,
    ) -> &super::agent_execution::observations::Pending {
        &self.native_execution_observations
    }

    pub(in crate::host) fn native_actor_outcomes(
        &self,
    ) -> &super::chat::retained_actor::OutcomesBroker {
        &self.native_actor_outcomes
    }

    pub(in crate::host) fn exited_queue_archive(
        &self,
    ) -> Arc<super::chat::queue_transfer::Archive> {
        self.exited_queue_archive.get()
    }

    pub(in crate::host) fn codex_listeners(&self) -> super::chat::CodexListenerRoots {
        self.codex_listeners.get()
    }

    pub(in crate::host) fn set_codex_listeners(&self, roots: super::chat::CodexListenerRoots) {
        self.codex_listeners.replace(roots);
    }

    pub(in crate::host) fn upgrade_evidence(&self) -> Option<Arc<crate::upgrade::handoff::Store>> {
        self.upgrade_evidence.get()
    }

    pub(in crate::host) fn set_upgrade_evidence(
        &self,
        store: Option<Arc<crate::upgrade::handoff::Store>>,
    ) {
        self.upgrade_evidence.replace(store);
    }

    pub(in crate::host) fn peers(&self) -> &super::device_trust::SharedPeers {
        &self.peers
    }

    pub(in crate::host) fn phone_access(&self) -> &super::phone_access::SharedPhoneAccess {
        &self.phone_access
    }

    pub(in crate::host) fn client_standing(&self) -> &SharedClientStanding {
        &self.client_standing
    }

    pub(in crate::host) fn exited_queue_transfers(
        &self,
    ) -> &super::chat::queue_transfer::SharedTransfers {
        &self.exited_queue_transfers
    }

    pub(in crate::host) fn chat_inventory_transfers(
        &self,
    ) -> &super::chat::inventory::SharedTransfers {
        &self.chat_inventory_transfers
    }

    pub(in crate::host) fn held_followups(&self) -> &SharedHeldFollowups {
        &self.held_followups
    }

    /// Reads the daemon's current startup readiness state without acquiring
    /// `HostMutex<HostState>`.
    pub(in crate::host) fn startup_state(&self) -> StartupState {
        self.lifecycle.startup_state()
    }

    /// Reads the daemon's current shutdown state without acquiring
    /// `HostMutex<HostState>`.
    pub(in crate::host) fn shutdown_state(&self) -> crate::terminal_ipc::ShutdownState {
        self.lifecycle.shutdown_state()
    }

    /// Fences attention alerts and retires pending notifications for an
    /// explicitly closed terminal without acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn close_terminal_attention(
        &self,
        terminal_id: TerminalId,
        expected: Option<&TerminalHandle>,
    ) {
        if self
            .presentation
            .close_terminal_attention_fence(terminal_id, expected)
            && let Some(notifications) = self.services.notifications()
        {
            notifications.retire(terminal_id);
        }
    }

    pub(in crate::host) fn watchers(&self) -> &watchers::SharedWatchers {
        &self.watchers_state
    }

    pub(in crate::host) fn presentation(&self) -> &presentation::SharedPresentation {
        &self.presentation
    }

    pub(in crate::host) fn chat_presentation(
        &self,
    ) -> &super::chat::presentation::SharedChatPresentation {
        &self.chat_presentation
    }

    pub(in crate::host) fn terminal_hooks(&self) -> &SharedTerminalHooks {
        &self.terminal_hooks
    }

    pub(in crate::host) fn execution_startups(&self) -> &SharedExecutionStartups {
        &self.execution_startups
    }

    pub(in crate::host) fn chat_bindings(&self) -> &SharedChatBindings {
        &self.chat_bindings
    }

    pub(in crate::host) fn history_retirement(&self) -> &SharedHistoryRetirement {
        &self.history_retirement
    }

    pub(in crate::host) fn claude_settings(&self) -> &super::chat::settings_watch::Watcher {
        &self.claude_settings
    }

    pub(in crate::host) fn recheck_history_readers(&self) {
        self.history_retirement.recheck();
    }

    /// Tells every model watcher except `origin` about an applied edit without
    /// acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn announce_model_edit(
        &self,
        origin: ClientId,
        sequence: u64,
        edit: &ModelEdit,
        effects: &crate::workspace_model::delta::EditEffects,
    ) {
        announce_model_edit_parts(
            &self.watchers_state,
            &self.history_retirement,
            &self.services,
            origin,
            sequence,
            edit,
            effects,
        );
    }

    pub(in crate::host) fn notification_snapshot(&self) -> crate::notifications::Snapshot {
        self.services.notifications().as_ref().map_or_else(
            || crate::notifications::Snapshot {
                diagnostic: Some("The daemon notification service is unavailable".into()),
                ..Default::default()
            },
            super::notifications::Handle::snapshot,
        )
    }

    /// Registers a mobile watch topic without taking `HostMutex<HostState>` for
    /// non-conversation topics. `MobileWatch::Conversation` still verifies chat
    /// membership under `HostMutex<HostState>`.
    pub(in crate::host) fn watch_mobile(
        &self,
        client: ClientId,
        topic: MobileWatch,
    ) -> Result<(), ProtocolError> {
        if matches!(topic, MobileWatch::Conversation(_)) {
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .watch_mobile(client, topic)
        } else {
            self.watchers_state.insert_mobile_watcher(client, topic);
            Ok(())
        }
    }
}

impl std::ops::Deref for HostLock {
    type Target = super::lock::HostMutex<HostState>;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

pub(crate) type SharedHost = Arc<HostLock>;

#[cfg(test)]
thread_local! {
    pub(super) static AFTER_SPAWN_RESERVATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Runs while a new terminal's program runs and its worker isn't here yet.
    pub(super) static BEFORE_TERMINAL_IS_HERE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) struct TerminalRecord {
    screen_lost_after_crash: bool,
    pub(super) session: TerminalSession,
    /// The exact pane and source that handed this worker its conversation.
    /// Kept with the replacement so one window's durable ACK cannot hide the
    /// handoff from another recovering its own saved copy.
    pub(super) chat_handoff: Option<(crate::model::CardId, TerminalId)>,
    pub(super) handle: TerminalHandle,
    pub(super) execution_environment: Option<crate::terminal_ipc::ChatExecutionEnvironment>,
    /// The actual validated worker command, independent of its issued pane.
    execution_recipe: Option<crate::model::LaunchRecipe>,
    options: TerminalSpawnOptions,
    lineage: Option<crate::terminal_ipc::TerminalLineage>,
    upgrade_sources: Vec<TerminalSession>,
    upgrade_relaunches: Vec<crate::terminal_ipc::UpgradeRelaunch>,
    running: bool,
    completion_observed: bool,
    last_exit: Option<TerminalExit>,
    event_sequence: u64,
    events: VecDeque<(u64, WireTerminalEvent)>,
    /// Stable provider metadata must survive eviction from the transition log.
    conversation_title: Option<(u64, String)>,
    /// Actual OSC/display title, separate from provider conversation metadata.
    display_title: Option<String>,
    working_directory: Option<(u64, PathBuf)>,
    /// The provider last reported running here, which decides whether the
    /// courier can alert this terminal. Its working state does not matter.
    agent_provider: Option<crate::agent::Provider>,
    /// The agent last seen here, which may have only left the foreground.
    pub(super) last_agent: Option<crate::model::agent_recovery::AgentProcessIdentity>,
    /// Whether the terminal's title was set while that agent ran. One from
    /// before is the shell's, or that of a program that left.
    agent_titled: bool,
    /// The terminal's settings-derived permission ceiling captured at launch,
    /// so later edits to provider settings files cannot raise it (#7875).
    pub(super) launched_ceiling: Option<crate::agent_execution::permission::Ceiling>,
}

impl TerminalRecord {
    pub(super) fn set_resume_hint(&mut self, hint: Option<&str>) -> bool {
        if self.session.resume_hint.as_deref() == hint {
            return false;
        }
        self.session.resume_hint = hint.map(str::to_owned);
        true
    }

    pub(super) fn execution_launch(&self) -> &crate::model::LaunchRecipe {
        self.execution_recipe
            .as_ref()
            .unwrap_or(&self.session.launch)
    }

    /// The title the provider last set, for the session directory.
    pub(super) fn conversation_title(&self) -> Option<&str> {
        self.conversation_title
            .as_ref()
            .map(|(_, title)| title.as_str())
    }

    /// What names a channel this terminal leads while an agent works here, not
    /// after it left for the shell: what the provider calls its
    /// agent's conversation here, else what the terminal's title does, which
    /// ranks below any provider's name. Muse titles its terminal with a name
    /// it picks at random.
    pub(super) fn channel_name(&self) -> Option<(String, crate::model::ChannelTitleSource)> {
        use crate::model::ChannelTitleSource::{Prompt, Provider};
        let provider = self.agent_provider?;
        let (title, source) = match self.conversation_title() {
            Some(title) => (title, Provider),
            None if provider == crate::agent::Provider::Muse => return None,
            None if !self.agent_titled => return None,
            None => (self.agent_terminal_title()?, Prompt),
        };
        crate::workspace_model::channel_title(title).map(|title| (title, source))
    }

    /// What that title calls the agent last reported running here.
    fn agent_terminal_title(&self) -> Option<&str> {
        self.agent_provider?
            .terminal_title(self.display_title.as_deref()?, self.current_directory())
    }

    /// The shell-reported working directory, falling back to the launch one.
    pub(super) fn current_directory(&self) -> &std::path::Path {
        self.working_directory
            .as_ref()
            .map_or(&self.session.launch.working_directory, |(_, path)| path)
    }
}

/// What the agent in a terminal says of its channel's name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::host) enum TerminalAgent {
    Absent,
    /// None was seen at the last look, but the one that was here may still
    /// be: it was stopped, the look failed, or the daemon just started.
    Unknown,
    /// The paired conversation's metadata is momentarily busy; retry.
    Busy,
    Unnamed,
    Named(String, crate::model::ChannelTitleSource),
}

impl HostState {
    pub(in crate::host) fn terminal_agent(&self, session: &TerminalSession) -> TerminalAgent {
        let expected = super::model::may_hold_agent(session);
        let Some(record) = self.terminals.get(&session.id) else {
            let retired_here = self.retired_terminals.contains(&session.id)
                || session.continuity.live_proof().as_ref() == Some(self.proof());
            // Not started again since the daemon was.
            return if expected && !retired_here {
                TerminalAgent::Unknown
            } else {
                TerminalAgent::Absent
            };
        };
        if !record.running {
            return TerminalAgent::Absent;
        }
        if crate::agent_execution::console_agent(&session.launch).is_some() {
            return self.console_terminal_agent(session);
        }
        if record.agent_provider.is_none() {
            let here = record
                .last_agent
                .map_or(expected, |agent| !agent.has_exited());
            return if here {
                TerminalAgent::Unknown
            } else {
                TerminalAgent::Absent
            };
        }
        record
            .channel_name()
            .map_or(TerminalAgent::Unnamed, |(title, source)| {
                TerminalAgent::Named(title, source)
            })
    }

    fn console_terminal_agent(&self, session: &TerminalSession) -> TerminalAgent {
        let Some(chat) = self
            .chats
            .get(&session.id)
            .filter(|chat| chat.accepts_execution_console(session))
        else {
            return TerminalAgent::Absent;
        };
        match chat.handle().conversation_naming() {
            Ok(naming) => naming
                .title()
                .map_or(TerminalAgent::Unnamed, |(title, source)| {
                    TerminalAgent::Named(title, source)
                }),
            Err(crate::chat::runtime::TitleUnavailable::Busy) => TerminalAgent::Busy,
            Err(crate::chat::runtime::TitleUnavailable::Poisoned) => TerminalAgent::Unnamed,
        }
    }
}

struct PendingPublication {
    handle: TerminalHandle,
    source: TerminalSession,
    pane: Option<crate::model::CardId>,
    original: PublicationSource,
    reservation: Option<super::workspace::PendingTerminal>,
    #[cfg(target_os = "linux")]
    deferred_workspace: bool,
}

enum PublicationSource {
    Observed(Option<(crate::model::CardId, u64)>),
    /// Staging an existing PTY did not open the model writer.
    AfterSelection,
}

pub(in crate::host) struct ClientPeer {
    pid: Option<u32>,
    /// That process by its identity, for a peer in one of the daemon's
    /// terminals or providers.
    process: Option<crate::daemon::holder_registry::Process>,
    requires_session_authority: bool,
    /// Whether the kernel proved this peer runs outside OS confinement on Linux.
    unconfined: bool,
    /// What the daemon saw of the peer's process inside a terminal.
    presenter: Option<std::sync::Arc<crate::agent_execution::Presenter>>,
    /// Its greeting was answered with a connection, not refused.
    admitted: bool,
}

#[derive(Default)]
pub(in crate::host) struct ClientStanding {
    peers: BTreeMap<ClientId, ClientPeer>,
    pub(in crate::host) agent_clients: BTreeMap<ClientId, crate::agent_execution::Lineage>,
    pub(in crate::host) agent_client_authorities:
        BTreeMap<ClientId, crate::agent_execution::Authority>,
    /// The chat each update connection closes next, for the person to resume.
    reopening: BTreeMap<ClientId, TerminalId>,
}

impl ClientStanding {
    pub(in crate::host) fn requires_session_authority(&self, client: ClientId) -> bool {
        self.peers
            .get(&client)
            .is_some_and(|peer| peer.requires_session_authority)
    }
}

/// Leaf-locked per-connection peer provenance and agent standing, shared
/// between `HostLock` and `HostState` so IPC dispatch, presenter lookup,
/// connection-standing checks, and peer/agent authentication never serialize
/// on `HostMutex<HostState>`.
///
/// Lock order: `HostMutex<HostState>` -> `SharedClientStanding` -> `SharedPeers`.
#[derive(Clone)]
pub(in crate::host) struct SharedClientStanding(Arc<super::lock::LeafMutex<ClientStanding>>);

impl SharedClientStanding {
    pub(in crate::host) fn new(leaf_watch: Arc<super::lock::LeafWatchSet>) -> Self {
        Self(Arc::new(super::lock::LeafMutex::watched(
            "client_standing",
            super::lock::rank::CLIENT_STANDING,
            leaf_watch,
            ClientStanding::default(),
        )))
    }

    #[track_caller]
    pub(in crate::host) fn lock(&self) -> super::lock::LeafGuard<'_, ClientStanding> {
        self.0.lock()
    }

    pub(in crate::host) fn record_peer(
        &self,
        client: ClientId,
        pid: Option<u32>,
        process: Option<crate::daemon::holder_registry::Process>,
        requires_session_authority: bool,
        unconfined: bool,
        presenter: Option<std::sync::Arc<crate::agent_execution::Presenter>>,
    ) {
        self.lock().peers.insert(
            client,
            ClientPeer {
                pid,
                process,
                requires_session_authority,
                unconfined,
                presenter,
                admitted: false,
            },
        );
    }

    /// The client's greeting is answered with a connection.
    pub(in crate::host) fn admit(&self, client: ClientId) {
        if let Some(peer) = self.lock().peers.get_mut(&client) {
            peer.admitted = true;
        }
    }

    pub(in crate::host) fn disconnect(&self, client: ClientId) {
        let mut standing = self.lock();
        standing.peers.remove(&client);
        standing.agent_clients.remove(&client);
        standing.agent_client_authorities.remove(&client);
        standing.reopening.remove(&client);
    }

    pub(in crate::host) fn reopens(&self, client: ClientId, chat: TerminalId) {
        self.lock().reopening.insert(client, chat);
    }

    pub(in crate::host) fn is_reopening(&self, client: ClientId, chat: TerminalId) -> bool {
        self.lock().reopening.get(&client) == Some(&chat)
    }

    pub(in crate::host) fn presenter(
        &self,
        client: ClientId,
    ) -> Option<std::sync::Arc<crate::agent_execution::Presenter>> {
        self.lock()
            .peers
            .get(&client)
            .and_then(|peer| peer.presenter.clone())
    }

    pub(in crate::host) fn person_shell(&self, client: ClientId) -> Option<TerminalId> {
        self.lock()
            .peers
            .get(&client)
            .and_then(|peer| peer.presenter.as_ref())
            .filter(|presenter| presenter.person)
            .map(|presenter| presenter.terminal)
    }

    pub(in crate::host) fn peer_pid(&self, client: ClientId) -> Option<u32> {
        self.lock().peers.get(&client).and_then(|peer| peer.pid)
    }

    /// The processes that are connected. One that is refused at each try isn't.
    pub(in crate::host) fn connected_pids(&self) -> BTreeSet<u32> {
        self.lock()
            .peers
            .values()
            .filter(|peer| peer.admitted)
            .filter_map(|peer| peer.pid)
            .collect()
    }

    pub(in crate::host) fn peer_process(
        &self,
        client: ClientId,
    ) -> Option<crate::daemon::holder_registry::Process> {
        self.lock()
            .peers
            .get(&client)
            .and_then(|peer| peer.process.clone())
    }

    pub(in crate::host) fn requires_session_authority(&self, client: ClientId) -> bool {
        self.lock()
            .peers
            .get(&client)
            .is_some_and(|peer| peer.requires_session_authority)
    }

    pub(in crate::host) fn peer_unconfined(&self, client: ClientId) -> bool {
        self.lock()
            .peers
            .get(&client)
            .is_some_and(|peer| peer.unconfined)
    }

    #[cfg(test)]
    pub(in crate::host) fn set_peer_unconfined(&self, client: ClientId, unconfined: bool) {
        let mut standing = self.lock();
        if let Some(peer) = standing.peers.get_mut(&client) {
            peer.unconfined = unconfined;
        } else {
            standing.peers.insert(
                client,
                ClientPeer {
                    pid: None,
                    process: None,
                    requires_session_authority: false,
                    unconfined,
                    presenter: None,
                    admitted: false,
                },
            );
        }
    }

    pub(in crate::host) fn acting_for(
        &self,
        client: ClientId,
    ) -> Option<crate::agent_execution::Lineage> {
        self.lock().agent_clients.get(&client).copied()
    }

    #[cfg(any(target_os = "linux", test))]
    pub(in crate::host) fn is_agent(&self, client: ClientId) -> bool {
        self.lock().agent_clients.contains_key(&client)
    }

    pub(in crate::host) fn standing(
        &self,
        client: ClientId,
    ) -> (Option<crate::agent_execution::Lineage>, bool) {
        let standing = self.lock();
        (
            standing.agent_clients.get(&client).copied(),
            standing
                .peers
                .get(&client)
                .is_some_and(|peer| peer.requires_session_authority),
        )
    }

    pub(in crate::host) fn authority(
        &self,
        client: ClientId,
    ) -> Option<crate::agent_execution::Authority> {
        self.lock().agent_client_authorities.get(&client).cloned()
    }

    pub(in crate::host) fn bind_agent(
        &self,
        client: ClientId,
        lineage: crate::agent_execution::Lineage,
        authority: crate::agent_execution::Authority,
    ) -> Result<(), &'static str> {
        let mut standing = self.lock();
        match standing.agent_clients.get(&client) {
            Some(bound) if *bound != lineage => {
                Err("This connection already acts for another agent session")
            }
            _ => {
                standing.agent_clients.insert(client, lineage);
                standing.agent_client_authorities.insert(client, authority);
                Ok(())
            }
        }
    }
}

#[cfg(target_os = "linux")]
struct DeferredTerminalAuthority {
    worker: TerminalHandle,
    source: TerminalSession,
    previous: Vec<TerminalSession>,
}

/// Open the workspace connections before making any of them visible to callers.
pub(super) struct WorkspaceConnections {
    model: super::model::Registry,
    workspace: Option<Arc<Mutex<super::model::Registry>>>,
    execution: Option<Arc<Mutex<super::model::Registry>>>,
    mailbox_seal: Option<Arc<crate::agent_execution::mailbox::Seal>>,
    delivered_frames: Option<Arc<super::model::DeliveredFrames>>,
}

impl WorkspaceConnections {
    pub(super) fn open(model: super::model::Registry) -> Self {
        let mailbox_seal = match model.mailbox_key() {
            Ok(key) => Some(Arc::new(crate::agent_execution::mailbox::Seal::new(key))),
            Err(error) => {
                tracing::error!(%error, "cannot read the mailbox key; messages are unavailable");
                None
            }
        };
        let delivered_frames = match model.open_delivered_frames() {
            Ok(frames) => Some(Arc::new(frames)),
            Err(error) => {
                tracing::error!(%error, "cannot open delivered mailbox frames");
                None
            }
        };
        let open = |writer| match model.execution_connection() {
            Ok(connection) => Some(Arc::new(Mutex::new(connection))),
            Err(error) => {
                tracing::error!(%error, writer, "cannot open the workspace registry writer");
                None
            }
        };
        let execution = open("agent execution");
        let workspace = open("workspace model");
        Self {
            model,
            workspace,
            execution,
            mailbox_seal,
            delivered_frames,
        }
    }

    pub(super) fn writers_available(&self) -> bool {
        self.execution.is_some() && self.workspace.is_some()
    }

    #[cfg(target_os = "linux")]
    pub(super) fn execution_writer(&mut self) -> Option<&mut super::model::Registry> {
        let connection = Arc::get_mut(self.execution.as_mut()?)?;
        Some(connection.get_mut().unwrap_or_else(|p| p.into_inner()))
    }

    pub(super) fn durable(&self) -> bool {
        self.mailbox_seal.is_some() && self.writers_available()
    }
}

pub(crate) struct HostState {
    recover_holders: bool,
    pub(super) recovery_socket: Option<PathBuf>,
    #[cfg(test)]
    pub(super) terminal_recovery_proc_root: Option<PathBuf>,
    /// Shared, never mutated: a redraw broadcast hands the same proof to every
    /// subscriber's queue, and cloning three `String`s per subscriber per frame
    /// made per-frame allocation scale with the number of attached views.
    proof: Arc<HostSessionProof>,
    turn: Option<DaemonTurn>,
    claim_epoch: uuid::Uuid,
    pub(super) leaf_watch: Arc<super::lock::LeafWatchSet>,
    pub(super) device_id: SharedDeviceId,
    /// Where this daemon allocates each Codex conversation's own listener.
    pub(super) codex_listeners: super::chat::SharedCodexListenerRoots,
    pub(super) terminals: presentation::TerminalRecords,
    terminal_completions: retention::Completions,
    pub(super) terminal_retirements: TerminalRetirements,
    spawning: BTreeSet<TerminalId>,
    /// The transcript each spawning terminal's worker opens, kept with its
    /// reservation until the terminal's record carries it.
    spawning_transcripts: BTreeMap<TerminalId, PathBuf>,
    /// What each terminal still spawning will run, so a Close can tell one
    /// about to start a Codex CLI on its conversation.
    spawning_terminals: BTreeMap<TerminalId, TerminalSession>,
    /// Terminal source and lineage protected while its retained chat closes.
    retained_terminal_closes: BTreeMap<TerminalId, TerminalId>,
    /// Terminals a chat is returning to, each by the chat whose claim covers
    /// it while it spawns.
    pub(super) handoff_terminals: BTreeMap<TerminalId, TerminalId>,
    /// Actual parent-owned records installed before an adoption commit. They
    /// remain listed and explicitly closeable if confirmation is unavailable.
    startup_custody: StartupCustody,
    #[cfg(target_os = "macos")]
    parked_update: Option<ParkedUpdate>,
    publication_pending: BTreeMap<TerminalId, PendingPublication>,
    /// Missing original owners after an acknowledged incomplete update. Their
    /// saved pane recipes are evidence, never automatic execution authority.
    paused_update_terminals: BTreeSet<TerminalId>,
    startup_recovery: Option<String>,
    /// Immutable accepted inventory survives a failed final unlink/fsync as
    /// well as its Store handle. This is live custody, not a durable retry or
    /// permission to replay any recipe.
    retained_startup_checkpoint: Option<crate::upgrade::handoff::Checkpoint>,
    /// Whose checkpoint this start set aside because its boot had ended, until
    /// what only that checkpoint records is saved.
    pub(super) update_ended_by_reboot: Option<HostSessionProof>,
    /// What this daemon started while startup recovery held original
    /// ownership, which that hold therefore does not cover.
    pub(super) recovery_independence: super::recovery_admission::Independence,
    #[cfg(test)]
    pub(super) test_fail_startup_commit: Option<TerminalId>,
    #[cfg(test)]
    test_checkpoint_failure_at: Option<(TerminalId, PathBuf)>,
    /// Covers the interval before a login's live TerminalRecord exists.
    browser_logins_spawning: BTreeSet<TerminalId>,
    pub(super) clients: BTreeMap<ClientId, Arc<DeliveryQueue>>,
    /// The durable shared sidebar model, installed by the daemon's entry point.
    ///
    /// `None` when its store could not be opened, and deliberately not an empty
    /// model: a window reads an empty model as "no window has seeded this yet"
    /// and answers by donating its own state, so serving one from a broken store
    /// would invite every window to re-seed on every connection. A failure is
    /// reported instead, and terminals keep working meanwhile.
    model: Option<super::model::Registry>,
    /// A managed replacement serves its adopted owners while reopening the
    /// workspace. This is separate from the startup custody hold.
    #[cfg(target_os = "linux")]
    pub(super) workspace_reopening: bool,
    #[cfg(target_os = "linux")]
    workspace_deferred_terminals: BTreeMap<TerminalId, DeferredTerminalAuthority>,
    #[cfg(target_os = "linux")]
    pub(super) workspace_deferred_native: BTreeMap<TerminalId, uuid::Uuid>,
    #[cfg(target_os = "linux")]
    pub(super) workspace_deferred_interaction: BTreeMap<TerminalId, uuid::Uuid>,
    /// The attachments a person used before then, if only to allow something
    /// that lasts, with what
    /// each ran with before they first did.
    #[cfg(target_os = "linux")]
    pub(super) workspace_deferred_use: BTreeMap<TerminalId, (uuid::Uuid, super::model::RanWith)>,
    /// Connections that authenticated as an agent session, and its lineage.
    pub(super) client_standing: SharedClientStanding,
    /// What linked computers' sessions hold on their connections.
    pub(super) peers: super::device_trust::SharedPeers,
    phone_access: super::phone_access::SharedPhoneAccess,
    /// Lock-independent background service handles shared with [`HostLock`].
    pub(super) services: services::ServiceHandles,
    /// Recent parsed Codex transcripts shared by the daemon's request workers.
    pub(super) rollouts: Arc<super::agent_execution::Rollouts>,
    /// The connections watching the device's load, and its sampler.
    pub(super) device_stats: super::device_stats::Watch,
    /// Signalled when mail is left, and when the daemon begins to stop, so a
    /// linked computer's watch for its sessions' mail answers.
    pub(super) mail_posted: Arc<super::model::MailPosted>,
    /// Lock-independent coordination for agent execution gates, reopened-run
    /// receipts, and console run acknowledgements. Shared with [`HostLock`] so
    /// external callers never need `HostMutex<HostState>`, while cleanup paths
    /// on `HostState` can still clear terminal entries atomically.
    pub(super) execution: execution::ExecutionCoordination,
    /// Exact work receipts retained for adopted restarts. Closing a restart
    /// that took no work leaves its agent stopped for a later resume.
    pub(super) idle_adoptions: BTreeMap<TerminalId, super::agent_execution::ChatWork>,
    /// Chats whose providers ran in the service that an update ended. They open
    /// again as soon as a window asks for them.
    pub(super) ended_with_update: BTreeSet<TerminalId>,
    /// Work sent to each resident instance, including before agent adoption.
    pub(super) chat_work_instances:
        BTreeMap<TerminalId, (uuid::Uuid, super::agent_execution::ChatWork)>,
    /// Precisely settled automation attachments whose final diagnostics stay
    /// readable after their provider and any paired console have stopped.
    stopped_automation_chats: BTreeMap<TerminalId, uuid::Uuid>,
    /// Conditional provider closes awaiting a definitive outcome.
    pub(super) retiring_providers: super::chat::presentation::RetiringProviders,
    /// The provider process in each terminal that showed, by calling it, that
    /// it runs the hook cagents installs for it. Lost with the daemon; the
    /// provider's next hook call shows it again.
    pub(super) terminal_hooks: SharedTerminalHooks,
    pub(super) execution_startups: SharedExecutionStartups,
    /// Observers reading the last committed registry while its writer opens.
    /// They reconnect for a baseline that includes startup reconciliation.
    #[cfg(target_os = "linux")]
    reopening_model_watchers: BTreeMap<ClientId, ReopeningModelWatch>,
    /// Leaf-locked notification watchers, pending activations, and mobile
    /// watch/bridge registry shared with [`HostLock`].
    pub(super) watchers_state: watchers::SharedWatchers,
    /// Which paired phones the mobile bridges' connections watch for; push
    /// wake reads it on its own thread.
    pub(super) phone_watch: Arc<super::notifications::phone_watch::PhoneWatch>,
    /// Leaf-locked terminal subscriptions, viewports, visibility, and active
    /// worker presentation handles shared with [`HostLock`].
    pub(super) presentation: presentation::SharedPresentation,
    pub(super) lifecycle: SharedLifecycle,
    shutdown_signal: tokio::sync::watch::Sender<()>,
    ordinary_exit_cleanup_retry: bool,
    /// An admitted checked Close owns its correlated reply through queueing.
    /// Its terminal may be the final startup owner blocking ordinary exit.
    custody_replies: BTreeSet<ClientId>,
    pub(super) inventory_generation: u64,
    terminal_list_cursors: BTreeMap<ClientId, inventory::Cursor>,

    pub(super) tally_updates: Arc<tokio::sync::Notify>,
    published_terminal_workers: removal::PublishedWorkers,
    retired_terminals: BTreeSet<TerminalId>,
    shutdown_capabilities: VecDeque<(ShutdownCapability, Instant)>,
    pub(super) native_chat_capacity: usize,
    /// Accounts chosen for launches whose conversations have yet to start.
    pub(super) account_reservations: super::agent_execution::account_selection::SharedReservations,
    /// Usage limits hosted conversations ran into, ahead of their accounts'
    /// next readings.
    pub(super) reported_limits: super::agent_execution::account_selection::SharedReportedLimits,
    pub(super) chat_presentation: super::chat::presentation::SharedChatPresentation,
    pub(super) chats: super::chat::presentation::ChatRecords,
    /// Shared watcher for Claude settings files across attached Claude chats.
    pub(super) claude_settings: Arc<super::chat::settings_watch::Watcher>,
    /// The attached windows holding follow-ups the person wrote for each
    /// conversation's next turn, which the courier lets go first.
    pub(super) held_followups: SharedHeldFollowups,
    pub(super) chat_handoffs: BTreeMap<TerminalId, super::chat::TerminalHandoff>,
    /// The exact source a handoff stopped and the execution that may resume it.
    pub(super) direct_chat_resumes: BTreeMap<TerminalId, super::chat::DirectResume>,
    /// The execution of each chat that goes on for one its provider refused
    /// before naming it, under the tool rules that one had.
    pub(super) unnamed_chat_resumes: BTreeMap<TerminalId, uuid::Uuid>,
    /// Chats being started, closed, moved, released or opened to read.
    pub(super) chat_spawning: super::chat::capacity::Reservations,
    /// The session taking over each conversation that is changing accounts.
    /// The original stays in `chat_spawning` until the successor has taken
    /// its place, though the move leaves the control gate in between.
    pub(super) account_moves: BTreeMap<TerminalId, TerminalId>,
    /// When the successor of each of those must have opened, by the original.
    /// Only a switch whose client waits for the answer has one.
    pub(super) account_move_deadlines: BTreeMap<TerminalId, Instant>,
    /// Terminal handoffs may resolve a different transcript than the request named.
    pub(super) transcript_handoffs: usize,
    /// Resident releases fence an allocation without advertising a new owner.
    pub(super) chat_releases: BTreeSet<TerminalId>,
    /// Subset of transition reservations that retire an exact original source.
    pub(super) chat_close_reservations: BTreeMap<TerminalId, super::chat::capacity::CloseRemoval>,
    pub(super) pane_chat_starts: BTreeMap<CardId, super::chat::pane_start::Claim>,
    /// Private inventory exclusions for exact historical cleanup reservations.
    pub(super) historical_chat_retirements: BTreeMap<TerminalId, crate::chat::Session>,
    pub(super) chat_bindings: SharedChatBindings,
    pub(super) native_closing: BTreeMap<TerminalId, super::chat::NativeClose>,
    pub(super) native_actor_outcomes: super::chat::retained_actor::OutcomesBroker,
    pub(super) native_execution_observations: super::agent_execution::observations::Pending,
    pub(super) native_actor_startups: BTreeMap<TerminalId, super::chat::retained_actor::Startup>,
    pub(super) native_adoption_failures: super::chat::AdoptionFailures,
    pub(crate) agent_observer: Arc<crate::agent::observe::Observer>,
    pub(super) agent_activity_wake: Arc<super::activity::Wake>,
    /// Provider listings running outside the control gate.
    pub(super) agent_probes: Arc<super::activity::Probes>,
    /// Exclusive upgrade barrier; ordinary client operations remain concurrent.
    pub(super) control_gate: Arc<super::control_gate::ControlGate>,
    pub(super) account_lifecycle: super::account_lifecycle::Reservations,
    pub(super) worktree_removals: super::worktree_removal::Reservations,
    pub(super) worktree_restores: super::worktree_removal::Restores,
    upgrade: Option<PreparedUpgrade>,
    /// Explicit conversation closure ends the need to retain its issued pane aliases.
    pub(super) unconfirmed_deliberate_closes: BTreeMap<TerminalId, (uuid::Uuid, u64)>,
    pub(super) upgrade_chats: BTreeMap<TerminalId, Vec<crate::upgrade::handoff::ChatSource>>,
    /// Account/environment origins of conversations observed in or ended from
    /// terminals, so a chat that takes one over keeps the terminal's settings
    /// rather than adopting a different window's environment.
    pub(super) terminal_conversation_origins: TerminalConversationOrigins,
    pub(super) chat_resolutions: BTreeMap<ClientId, super::chat::upgrade_resolution::Attempt>,
    pub(super) history_retirement: SharedHistoryRetirement,
    pub(super) exited_queue_transfers: super::chat::queue_transfer::SharedTransfers,
    pub(super) chat_inventory_transfers: super::chat::inventory::SharedTransfers,
    pub(super) exited_queue_archive: super::chat::queue_transfer::SharedArchive,
    /// Where this daemon's upgrade handoff keeps durable evidence, including
    /// retained conversations a restore could not reattach.
    pub(super) upgrade_evidence: SharedUpgradeEvidence,
}

/// Identifies a provider conversation in a specific account home for tracking
/// terminal-originated account settings.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::host) struct TerminalConversationKey {
    provider: crate::agent::Provider,
    session_id: String,
    session_root: Option<PathBuf>,
}

impl TerminalConversationKey {
    pub(in crate::host) fn for_launch(launch: &crate::chat::Launch) -> Option<Self> {
        Some(terminal_conversation_key(
            launch.provider,
            launch.session_id.as_deref()?,
            &launch.recipe,
        ))
    }

    /// The provider number is stable on the wire. Frame the variable-length
    /// fields and keep non-UTF-8 home directories distinct.
    pub(in crate::host) fn storage_id(&self) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update((self.provider as u32).to_le_bytes());
        hash.update((self.session_id.len() as u64).to_le_bytes());
        hash.update(self.session_id.as_bytes());
        if let Some(root) = &self.session_root {
            hash.update([1]);
            hash.update(root.as_os_str().as_encoded_bytes());
        }
        hash.finalize().into()
    }
}

/// Account/environment provenance of a conversation that ran in a terminal.
#[derive(Clone)]
pub(in crate::host) enum TerminalConversationOrigin {
    /// Exact verified environment captured from a live process (for example
    /// before `end_codex` stopped it) or from a terminal launched with an
    /// explicit execution environment.
    Exact(crate::terminal_ipc::ChatExecutionEnvironment),
    /// A daemon-spawned terminal whose shell inherited the daemon's
    /// environment plus its launch recipe, never a window's environment.
    Daemon {
        environment: BTreeMap<String, String>,
        unset_environment: BTreeSet<String>,
    },
}

impl std::fmt::Debug for TerminalConversationOrigin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exact(environment) => formatter.debug_tuple("Exact").field(environment).finish(),
            Self::Daemon {
                environment,
                unset_environment,
            } => formatter
                .debug_struct("Daemon")
                .field("environment_keys", &environment.len())
                .field("unset_environment", unset_environment)
                .finish(),
        }
    }
}

#[derive(Default)]
pub(in crate::host) struct TerminalConversationOrigins {
    entries: BTreeMap<TerminalConversationKey, TerminalConversationOrigin>,
    order: VecDeque<TerminalConversationKey>,
}

impl TerminalConversationOrigins {
    fn insert(&mut self, key: TerminalConversationKey, origin: TerminalConversationOrigin) {
        if matches!(
            self.entries.get(&key),
            Some(TerminalConversationOrigin::Exact(_))
        ) && matches!(origin, TerminalConversationOrigin::Daemon { .. })
        {
            return;
        }
        if self.entries.contains_key(&key) {
            self.order.retain(|existing| existing != &key);
        }
        self.entries.insert(key.clone(), origin);
        self.order.push_back(key);
        while self.entries.len() > MAX_TERMINAL_CONVERSATION_ORIGINS {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn remove(&mut self, key: &TerminalConversationKey) {
        if self.entries.remove(key).is_some() {
            self.order.retain(|existing| existing != key);
        }
    }

    fn get(&self, key: &TerminalConversationKey) -> Option<&TerminalConversationOrigin> {
        self.entries.get(key)
    }
}

fn canonicalize_with_missing_suffix(path: &std::path::Path) -> PathBuf {
    let mut existing = path;
    let mut suffix = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            return path.to_path_buf();
        };
        suffix.push(name);
        let Some(parent) = existing.parent() else {
            return path.to_path_buf();
        };
        existing = parent;
    }
    let mut resolved = std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
    for part in suffix.into_iter().rev() {
        resolved.push(part);
    }
    resolved
}

pub(in crate::host) fn conversation_root_variables(
    provider: crate::agent::Provider,
) -> &'static [&'static str] {
    provider.ambient_root_env_vars()
}

fn terminal_conversation_root(
    provider: crate::agent::Provider,
    recipe: &crate::model::LaunchRecipe,
) -> Option<PathBuf> {
    let mut with_ambient = recipe.clone();
    for &name in conversation_root_variables(provider) {
        if !with_ambient.environment.contains_key(name)
            && !with_ambient.unset_environment.contains(name)
            && let Ok(value) = std::env::var(name)
        {
            with_ambient.environment.insert(name.into(), value);
        }
    }
    let root = provider.session_root(&with_ambient)?;
    Some(canonicalize_with_missing_suffix(&root))
}

fn terminal_conversation_key(
    provider: crate::agent::Provider,
    session_id: &str,
    recipe: &crate::model::LaunchRecipe,
) -> TerminalConversationKey {
    TerminalConversationKey {
        provider,
        session_id: session_id.to_owned(),
        session_root: terminal_conversation_root(provider, recipe),
    }
}

/// A checkpoint saved and awaiting this daemon's exit.
struct PreparedUpgrade {
    store: crate::upgrade::handoff::Store,
    checkpoint: crate::upgrade::handoff::Checkpoint,
    /// The relaunched terminals' processes, stopped only once the checkpoint
    /// is final.
    frozen: Vec<crate::terminal::UpgradeSnapshot>,
    relaunch_agents: bool,
    /// Where carried terminals' holders wait, prepared before the checkpoint.
    holders: Option<std::path::PathBuf>,
    /// Exact registered owners promised uninterrupted process continuity by a
    /// confirmed update. Errors must orphan these owners, never release them.
    continuing: Vec<TerminalHandle>,
    /// Stable lossless reader/input cuts remain reversible until every carry
    /// or emergency preservation outcome has settled, including final-save failure.
    prepared_input: Vec<PreparedTerminalInput>,
}

/// A unique reversible PTY cut, separate from the existing pidfd process
/// freezes. Cancellation never certifies ownership transfer or reader restart.
struct PreparedTerminalInput {
    handle: TerminalHandle,
    token: Arc<AtomicBool>,
    resumed: crossbeam_channel::Receiver<Result<(), String>>,
}

impl PreparedTerminalInput {
    fn prepare(handle: TerminalHandle) -> Result<Self, crate::terminal::InputHandoffRefusal> {
        let token = Arc::new(AtomicBool::new(true));
        let (reply, resumed) = crossbeam_channel::bounded(1);
        // Own rollback before sending: timeout or any later save/refusal must
        // cancel this exact token, never a subsequent preparation.
        let cut = Self {
            handle,
            token,
            resumed,
        };
        cut.handle.prepare_input_handoff(cut.token.clone(), reply)?;
        Ok(cut)
    }
}

impl Drop for PreparedTerminalInput {
    fn drop(&mut self) {
        self.handle.cancel_input_handoff(&self.token);
        match self.resumed.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::error!(%error, "terminal input rollback remains unconfirmed; original owner stays fenced")
            }
            Err(error) => {
                tracing::error!(%error, "terminal input cut outcome remains unconfirmed; original owner stays fenced")
            }
        }
    }
}

impl HostState {
    /// Whether this conversation is available for work, including one that
    /// will reopen its provider when the next work arrives.
    pub(super) fn chat_availability(&self, id: TerminalId) -> super::chat::Availability {
        use super::chat::Availability;
        self.chats.get(&id).map_or(Availability::Exited, |record| {
            Availability::of(&record.handle(), self.retiring_providers.contains_key(&id))
        })
    }

    /// Whether this daemon has a record of the conversation's own process, not
    /// only a page of its saved history, which a window can open once the
    /// process is gone.
    pub(super) fn hosts_chat(&self, id: TerminalId) -> bool {
        self.chats
            .get(&id)
            .is_some_and(|record| !record.handle().is_read_only_history())
    }

    /// Keep the Claude settings watcher aligned with whether `id` is a live
    /// attached Claude conversation.
    pub(super) fn sync_claude_settings_watch(&self, id: TerminalId) {
        if !self.shutting_down()
            && let Some(record) = self.chats.get(&id)
            && record.session().launch.provider == crate::agent::Provider::Claude
            && record.has_subscribers()
            && !record.handle().is_read_only_history()
            && record.handle().provider_running()
        {
            self.claude_settings
                .watch(id, record.handle(), &record.session().launch.recipe);
        } else {
            self.claude_settings.unwatch(id);
        }
    }

    /// Publishes metadata from the chat `id`, just put in `chats`.
    pub(super) fn chat_added(&mut self, id: TerminalId) {
        self.publish_chat_added(id, false);
    }

    /// As [`Self::chat_added`], when `id` reattached to a provider that
    /// survived an earlier daemon.
    pub(super) fn chat_reattached(&mut self, id: TerminalId) {
        self.publish_chat_added(id, true);
    }

    fn publish_chat_added(&mut self, id: TerminalId, reattached: bool) {
        self.stopped_automation_chats.remove(&id);
        self.services.sandbox_approvals().remove_chat(id);
        self.native_actor_outcomes.forget(id);
        self.sync_claude_settings_watch(id);
        if let (Some(work), Some(record)) = (self.services.work(), self.chats.get(&id)) {
            work.chat_added(id, record.session().launch.provider);
        }
        super::unfinished::hosted(self, id, reattached);
        if reattached {
            super::chat::transcript_flush::reattached(self, id);
        }
        if let Some(titles) = self.services.channel_titles() {
            titles.offer(super::workspace::titles::Target::Chat(id));
        }
        if let Some(courier) = self.services.mailbox() {
            courier.wake();
        }
        if self
            .chats
            .get(&id)
            .is_some_and(super::chat::Record::unsubscribed_history)
        {
            self.recheck_history_readers();
        }
    }

    pub(super) fn mark_automation_chat_stopped(
        &mut self,
        id: TerminalId,
        instance: uuid::Uuid,
    ) -> Result<(), String> {
        if !self.chats.get(&id).is_some_and(|record| {
            record.execution_instance() == instance && record.handle().is_completed()
        }) {
            return Err("The automation provider changed before its stop was recorded".into());
        }
        if self.stopped_automation_chats.insert(id, instance) != Some(instance) {
            self.inventory_changed();
        }
        Ok(())
    }

    pub(super) fn automation_chat_stopped(&self, record: &super::chat::Record) -> bool {
        self.stopped_automation_chats.get(&record.session().id)
            == Some(&record.execution_instance())
    }

    pub(super) fn recheck_history_readers(&self) {
        self.history_retirement.recheck();
    }

    /// Clear the exact transition token and wake an orphan it could have
    /// deferred. A release's own refusal leaves the same reader eligible.
    pub(super) fn clear_chat_reservation(&mut self, source: &crate::chat::Session) -> bool {
        if self.chat_spawning.get(&source.id) != Some(source) {
            return false;
        }
        self.chat_spawning.remove(&source.id);
        self.account_moves.remove(&source.id);
        self.account_move_deadlines.remove(&source.id);
        if let Some(retirement) = self.retiring_providers.remove(&source.id) {
            retirement.finish();
            if let Some(courier) = self.services.mailbox() {
                courier.wake();
            }
        }
        if !self.chat_releases.remove(&source.id)
            && self
                .chats
                .get(&source.id)
                .is_some_and(super::chat::Record::unsubscribed_history)
        {
            self.recheck_history_readers();
        }
        true
    }

    pub(super) fn enable_holder_recovery(&mut self) {
        self.recover_holders = true;
    }
    pub(crate) fn new(run: impl Into<DaemonRun>) -> Self {
        let DaemonRun { proof, turn } = run.into();
        let leaf_watch = super::lock::LeafWatchSet::new();
        let proof = Arc::new(proof);
        let mail_posted = Arc::<super::model::MailPosted>::default();
        let watchers_state = watchers::SharedWatchers::new(
            Arc::clone(&proof),
            Arc::clone(&leaf_watch),
            Arc::clone(&mail_posted),
        );
        let presentation = presentation::SharedPresentation::new(
            Arc::clone(&proof),
            watchers_state.clone(),
            Arc::clone(&leaf_watch),
        );
        let chat_presentation = super::chat::presentation::SharedChatPresentation::new(
            Arc::clone(&proof),
            watchers_state.clone(),
            Arc::clone(&leaf_watch),
        );
        let chats = super::chat::presentation::ChatRecords::new(chat_presentation.clone());
        let lifecycle = SharedLifecycle::default();
        Self {
            recover_holders: false,
            recovery_socket: None,
            #[cfg(test)]
            terminal_recovery_proc_root: None,
            account_lifecycle: Default::default(),
            worktree_removals: Default::default(),
            worktree_restores: Default::default(),
            proof,
            turn,
            claim_epoch: uuid::Uuid::new_v4(),
            device_id: SharedDeviceId::new(Arc::clone(&leaf_watch)),
            codex_listeners: super::chat::SharedCodexListenerRoots::new(
                super::chat::CodexListenerRoots::in_temporary_directory(),
            ),
            terminals: presentation::TerminalRecords::new(presentation.clone()),
            terminal_completions: retention::Completions::default(),
            terminal_retirements: TerminalRetirements::new(presentation.clone()),
            spawning: BTreeSet::new(),
            spawning_transcripts: BTreeMap::new(),
            spawning_terminals: BTreeMap::new(),
            retained_terminal_closes: BTreeMap::new(),
            handoff_terminals: BTreeMap::new(),
            startup_custody: StartupCustody::new(lifecycle.clone()),
            #[cfg(target_os = "macos")]
            parked_update: None,
            publication_pending: BTreeMap::new(),
            paused_update_terminals: BTreeSet::new(),
            startup_recovery: None,
            retained_startup_checkpoint: None,
            update_ended_by_reboot: None,
            recovery_independence: Default::default(),
            #[cfg(test)]
            test_fail_startup_commit: None,
            #[cfg(test)]
            test_checkpoint_failure_at: None,
            browser_logins_spawning: BTreeSet::new(),
            clients: BTreeMap::new(),
            model: None,
            #[cfg(target_os = "linux")]
            workspace_reopening: false,
            #[cfg(target_os = "linux")]
            workspace_deferred_terminals: BTreeMap::new(),
            #[cfg(target_os = "linux")]
            workspace_deferred_native: BTreeMap::new(),
            #[cfg(target_os = "linux")]
            workspace_deferred_interaction: BTreeMap::new(),
            #[cfg(target_os = "linux")]
            workspace_deferred_use: BTreeMap::new(),
            client_standing: SharedClientStanding::new(Arc::clone(&leaf_watch)),
            peers: Default::default(),
            phone_access: Default::default(),
            services: services::ServiceHandles::default(),
            rollouts: Arc::default(),
            device_stats: Default::default(),
            mail_posted,
            execution: execution::ExecutionCoordination::default(),
            idle_adoptions: BTreeMap::new(),
            ended_with_update: BTreeSet::new(),
            chat_work_instances: BTreeMap::new(),
            stopped_automation_chats: BTreeMap::new(),
            retiring_providers: super::chat::presentation::RetiringProviders::new(
                chat_presentation.clone(),
            ),
            terminal_hooks: SharedTerminalHooks::new(Arc::clone(&leaf_watch)),
            execution_startups: SharedExecutionStartups::new(Arc::clone(&leaf_watch)),
            #[cfg(target_os = "linux")]
            reopening_model_watchers: BTreeMap::new(),
            watchers_state,
            phone_watch: Arc::default(),
            presentation,
            lifecycle,
            shutdown_signal: tokio::sync::watch::Sender::new(()),
            ordinary_exit_cleanup_retry: false,
            custody_replies: BTreeSet::new(),
            inventory_generation: 0,
            terminal_list_cursors: BTreeMap::new(),
            tally_updates: Arc::new(tokio::sync::Notify::new()),
            published_terminal_workers: Default::default(),
            retired_terminals: BTreeSet::new(),
            shutdown_capabilities: VecDeque::new(),
            native_chat_capacity: crate::native_chat_capacity::DEFAULT_LIMIT as usize,
            account_reservations: Default::default(),
            reported_limits: Default::default(),
            chat_presentation,
            chats,
            claude_settings: super::chat::settings_watch::Watcher::new(),
            held_followups: SharedHeldFollowups::new(Arc::clone(&leaf_watch)),
            chat_handoffs: BTreeMap::new(),
            direct_chat_resumes: BTreeMap::new(),
            unnamed_chat_resumes: BTreeMap::new(),
            chat_spawning: Default::default(),
            account_moves: BTreeMap::new(),
            account_move_deadlines: BTreeMap::new(),
            transcript_handoffs: 0,
            chat_releases: BTreeSet::new(),
            chat_close_reservations: BTreeMap::new(),
            pane_chat_starts: BTreeMap::new(),
            historical_chat_retirements: BTreeMap::new(),
            chat_bindings: SharedChatBindings::new(Arc::clone(&leaf_watch)),
            native_closing: BTreeMap::new(),
            native_actor_outcomes: Default::default(),
            native_execution_observations: Default::default(),
            native_actor_startups: BTreeMap::new(),
            native_adoption_failures: Default::default(),
            agent_observer: Arc::new(crate::agent::observe::Observer::new()),
            agent_activity_wake: Arc::new(super::activity::Wake::default()),
            agent_probes: Arc::default(),
            control_gate: Arc::default(),
            upgrade: None,
            unconfirmed_deliberate_closes: BTreeMap::new(),
            upgrade_chats: BTreeMap::new(),
            terminal_conversation_origins: Default::default(),
            chat_resolutions: BTreeMap::new(),
            history_retirement: SharedHistoryRetirement::new(Arc::clone(&leaf_watch)),
            exited_queue_transfers: Default::default(),
            chat_inventory_transfers: Default::default(),
            exited_queue_archive: Default::default(),
            upgrade_evidence: Default::default(),
            leaf_watch,
        }
    }

    pub(crate) fn proof(&self) -> &HostSessionProof {
        &self.proof
    }

    pub(super) fn has_committed_upgrade(&self) -> bool {
        self.upgrade.is_some()
    }

    /// The shared proof, for a broadcast that must not clone it per subscriber.
    pub(crate) fn proof_handle(&self) -> Arc<HostSessionProof> {
        Arc::clone(&self.proof)
    }

    pub(in crate::host) fn record_terminal_conversation_origin(
        &mut self,
        provider: crate::agent::Provider,
        session_id: &str,
        recipe: &crate::model::LaunchRecipe,
        origin: TerminalConversationOrigin,
    ) {
        let key = terminal_conversation_key(provider, session_id, recipe);
        self.terminal_conversation_origins.insert(key, origin);
    }

    pub(in crate::host) fn record_terminal_recipe_origin(
        &mut self,
        recipe: &crate::model::LaunchRecipe,
        execution_environment: Option<&crate::terminal_ipc::ChatExecutionEnvironment>,
    ) {
        let Some(provider) = crate::agent::Provider::from_program(&recipe.program) else {
            return;
        };
        let Some(session_id) = provider.resume_id(&recipe.arguments) else {
            return;
        };
        let origin = match execution_environment {
            Some(environment) => TerminalConversationOrigin::Exact(environment.clone()),
            None => TerminalConversationOrigin::Daemon {
                environment: recipe.environment.clone(),
                unset_environment: recipe.unset_environment.clone(),
            },
        };
        self.record_terminal_conversation_origin(provider, session_id, recipe, origin);
    }

    pub(in crate::host) fn record_terminal_record_origin(&mut self, record: &TerminalRecord) {
        if let Some(recipe) = record.session.agent_resume_recipe() {
            self.record_terminal_recipe_origin(&recipe, record.execution_environment.as_ref());
        }
    }

    pub(in crate::host) fn forget_terminal_conversation_origin(
        &mut self,
        key: &TerminalConversationKey,
    ) {
        self.terminal_conversation_origins.remove(key);
    }

    #[cfg(test)]
    pub(in crate::host) fn terminal_conversation_origin(
        &self,
        provider: crate::agent::Provider,
        session_id: &str,
        recipe: &crate::model::LaunchRecipe,
    ) -> Option<TerminalConversationOrigin> {
        self.terminal_origin_for(&terminal_conversation_key(provider, session_id, recipe))
    }

    pub(in crate::host) fn terminal_origin_for(
        &self,
        key: &TerminalConversationKey,
    ) -> Option<TerminalConversationOrigin> {
        let provider = key.provider;
        let session_id = key.session_id.as_str();
        let mut found = self.terminal_conversation_origins.get(key).cloned();
        if matches!(found, Some(TerminalConversationOrigin::Exact(_))) {
            return found;
        }
        for (id, record) in &self.terminals {
            if self.chats.contains_key(id) {
                continue;
            }
            let Some(terminal_recipe) = record.session.agent_resume_recipe() else {
                continue;
            };
            if crate::agent::Provider::from_program(&terminal_recipe.program) != Some(provider)
                || provider.resume_id(&terminal_recipe.arguments) != Some(session_id)
                || terminal_conversation_key(provider, session_id, &terminal_recipe) != *key
            {
                continue;
            }
            if let Some(environment) = &record.execution_environment {
                return Some(TerminalConversationOrigin::Exact(environment.clone()));
            }
            found.get_or_insert(TerminalConversationOrigin::Daemon {
                environment: terminal_recipe.environment,
                unset_environment: terminal_recipe.unset_environment,
            });
        }
        found
    }

    pub(crate) fn register_client(&mut self, client_id: ClientId) -> Arc<DeliveryQueue> {
        let delivery = Arc::new(DeliveryQueue::new(client_id, DEFAULT_CLIENT_QUEUE_CAPACITY));
        if self
            .lifecycle
            .snapshot()
            .ordinary_exit_registration_closed()
        {
            // The existing writer closes both stream directions when this
            // already-closed queue drains; its reader cannot hang final join.
            delivery.close_after_drain();
            return delivery;
        }
        // Whoever comes too late for this daemon asks the next one.
        if self.control_gate.is_closed() {
            delivery.part(self.proof());
            return delivery;
        }
        self.clients.insert(client_id, Arc::clone(&delivery));
        self.watchers_state
            .register_client(client_id, Arc::clone(&delivery));
        delivery
    }

    #[cfg(test)]
    pub(super) fn record_client_peer(
        &mut self,
        client: ClientId,
        pid: Option<u32>,
        requires_session_authority: bool,
        presenter: Option<std::sync::Arc<crate::agent_execution::Presenter>>,
    ) {
        if self.clients.contains_key(&client) {
            self.client_standing.record_peer(
                client,
                pid,
                None,
                requires_session_authority,
                false,
                presenter,
            );
        }
    }

    /// Subscribes `client_id` to terminal-inventory edges. Repeating it is
    /// harmless, so a reconnecting observer never has to track whether its
    /// previous subscription survived.
    #[cfg(test)]
    pub(crate) fn watch_terminals(&mut self, client_id: ClientId) {
        self.watchers_state.watch_terminals(client_id);
    }

    /// Drops a departing client's delivery identity without unregistering its
    /// subscriptions, which is all a committed shutdown may still do.
    pub(crate) fn forget_client_delivery(&mut self, client_id: ClientId) {
        self.terminal_list_cursors.remove(&client_id);
        self.phone_watch.forget(client_id);
        self.chat_resolutions.remove(&client_id);
        self.exited_queue_transfers.remove(client_id);
        self.chat_inventory_transfers.remove(client_id);
        let watched = self.watchers_state.disconnect_client(client_id).is_some();
        if let Some(notifications) = self.services.notifications() {
            if watched {
                notifications.presence(client_id, None);
            }
            notifications.forget(client_id);
        }
        self.clients.remove(&client_id);
        #[cfg(target_os = "linux")]
        self.forget_reopening_model(client_id);
        self.client_standing.disconnect(client_id);
        self.peers.disconnect(client_id);
        self.phone_access.disconnect(client_id);
    }

    /// Installs the durable shared sidebar model.
    ///
    /// The daemon's entry point opens the store, not [`HostState::new`]: a host
    /// constructed for a test must not reach into the user's data directory, and
    /// a daemon that cannot open the store still has terminals to host.
    #[cfg(test)]
    pub(crate) fn install_model(&mut self, registry: super::model::Registry) -> bool {
        self.install_workspace(WorkspaceConnections::open(registry))
    }

    pub(super) fn install_workspace(&mut self, mut workspace: WorkspaceConnections) -> bool {
        let durable = workspace.durable();
        // Waiters for mail, such as a linked computer's relay, watch the
        // host's own signal, which every store opened since then shares.
        workspace.model.share_mail_posted(self.mail_posted.clone());
        for writer in [&workspace.workspace, &workspace.execution]
            .into_iter()
            .flatten()
        {
            writer
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .share_mail_posted(self.mail_posted.clone());
        }
        self.mail_posted.notify();
        self.model = Some(workspace.model);
        self.services.set_workspace_registry(workspace.workspace);
        if let Some(execution) = &workspace.execution
            && let Err(error) = self
                .services
                .owed_modes()
                .load(&execution.lock().unwrap_or_else(|p| p.into_inner()))
        {
            tracing::warn!(%error, "cannot read which conversations are to get a permission mode back");
        }
        self.services.set_execution_registry(workspace.execution);
        self.services.set_mailbox_seal(workspace.mailbox_seal);
        self.services
            .set_delivered_frames(workspace.delivered_frames);
        #[cfg(target_os = "linux")]
        for (&client, &watch) in &self.reopening_model_watchers {
            if watch != ReopeningModelWatch::Offered
                && let Some(delivery) = self.clients.get(&client)
            {
                delivery.close_after_drain();
            }
        }
        durable
    }

    pub(super) fn model_path(&self) -> Option<&std::path::Path> {
        self.model.as_ref().map(super::model::Registry::path)
    }

    pub(super) fn inventory_changed(&mut self) {
        self.inventory_generation += 1;
        self.tally_updates.notify_one();
        self.mobile_sessions_changed();
    }

    #[cfg(test)]
    pub(super) fn watch_notifications(
        &mut self,
        client: ClientId,
        presence: crate::notifications::Presence,
    ) -> Option<crate::notifications::Target> {
        let notifications = self.services.notifications();
        let (previous, activation) =
            self.watchers_state
                .watch_notifications(client, presence, notifications.as_ref());
        if let Some(previous) = previous {
            self.recheck_dropped_window_history(&previous);
        }
        activation
    }

    pub(super) fn command_window_open(&self) -> bool {
        self.watchers_state.command_window_open()
    }

    pub(super) fn window_claims_session(&self, session: TerminalId) -> bool {
        self.watchers_state.window_claims_session(session)
    }

    pub(super) fn recheck_dropped_window_history(&self, previous: &crate::notifications::Presence) {
        self.recheck_dropped_session_ids(&previous.sessions);
    }

    pub(super) fn recheck_dropped_session_ids(&self, dropped: &[TerminalId]) {
        if dropped.iter().any(|id| {
            self.chats
                .get(id)
                .is_some_and(super::chat::Record::unsubscribed_history)
                && !self.window_claims_session(*id)
        }) {
            self.recheck_history_readers();
        }
    }

    pub(super) fn watch_mobile(
        &mut self,
        client: ClientId,
        topic: MobileWatch,
    ) -> Result<(), ProtocolError> {
        if let MobileWatch::Conversation(chat) = topic
            && self.chats.get(&chat).is_none_or(|record| {
                !record.has_subscriber(client)
                    || (record.handle().is_completed()
                        && !record.handle().owns_work()
                        && !record.handle().provider_parked()
                        && !record.returning_terminal()
                        && !super::chat::resumes_ended(&record.handle()))
            })
        {
            return Err(not_found(chat));
        }
        self.watchers_state.insert_mobile_watcher(client, topic);
        Ok(())
    }

    /// Rearm before taking the snapshot. A change racing that read is either
    /// visible in its result or advances the next snapshot.
    #[cfg(test)]
    pub(super) fn mobile_snapshot_started(&self, client: ClientId, topic: MobileWatch) {
        self.watchers_state.mobile_snapshot_started(client, topic);
    }

    #[cfg(test)]
    pub(super) fn register_mobile_bridge(
        &mut self,
        client: ClientId,
        endpoints: MobileBridgeEndpoints,
    ) {
        self.watchers_state
            .register_mobile_bridge(client, endpoints);
    }

    #[cfg(test)]
    pub(super) fn mobile_bridges(
        &self,
        client: ClientId,
        include_endpoints: bool,
    ) -> (usize, Vec<MobileBridgeEndpoints>) {
        self.watchers_state
            .mobile_bridges(client, include_endpoints)
    }

    pub(super) fn mobile_sessions_changed(&self) {
        self.watchers_state.mobile_sessions_changed();
    }

    pub(super) fn mobile_chat_ended(&mut self, id: TerminalId) {
        self.watchers_state.mobile_chat_ended(id);
    }

    /// Takes `id`'s record out of the host.
    ///
    /// Keep disposal of the record outside the lock. Dropping its last local
    /// handle schedules a join. Where the caller needs proof of teardown,
    /// close the exact handle explicitly without holding the host.
    #[must_use = "drop the record only after unlocking the host"]
    pub(super) fn remove_chat(&mut self, id: TerminalId) -> Option<super::chat::Record> {
        let record = self.chats.remove(&id)?;
        self.services.sandbox_approvals().remove_chat(id);
        self.claude_settings.unwatch(id);
        self.native_actor_outcomes.forget(id);
        self.chat_work_instances.remove(&id);
        self.execution.remove_console_run_read(id);
        self.stopped_automation_chats.remove(&id);
        self.unconfirmed_deliberate_closes.remove(&id);
        self.chat_presentation
            .set_has_unconfirmed_deliberate_closes(!self.unconfirmed_deliberate_closes.is_empty());
        self.direct_chat_resumes.remove(&id);
        self.unnamed_chat_resumes.remove(&id);
        self.exited_queue_archive
            .get()
            .forget_resident(record.execution_instance());
        if self
            .services
            .unfinished()
            .is_some_and(|unfinished| unfinished.removed(id))
        {
            self.watchers_state.notifications_changed();
        }
        self.mobile_chat_ended(id);
        if let Some(work) = self.services.work() {
            work.activity_changed(id);
        }
        // Its lineage may have no live conversation left for its messages.
        if let Some(courier) = self.services.mailbox() {
            courier.wake();
        }
        if record.owns_execution_console()
            && let Some(titles) = self.services.channel_titles()
        {
            titles.offer(super::workspace::titles::Target::Terminal(id));
        }
        Some(record)
    }

    #[cfg(test)]
    pub(super) fn notifications_changed(&self) {
        self.watchers_state.notifications_changed();
    }

    #[cfg(test)]
    pub(super) fn activate_notification(
        &mut self,
        target: crate::notifications::Target,
        source_session: Option<TerminalId>,
        remembered_window: Option<&str>,
    ) -> String {
        self.activate_notification_destination(target, source_session, remembered_window, None)
            .window
    }

    #[cfg(test)]
    pub(super) fn activate_notification_destination(
        &mut self,
        target: crate::notifications::Target,
        source_session: Option<TerminalId>,
        remembered_window: Option<&str>,
        preferred: Option<&crate::notifications::Destination>,
    ) -> crate::notifications::Destination {
        self.watchers_state.activate_notification_destination(
            target,
            source_session,
            remembered_window,
            preferred,
        )
    }

    pub(super) fn subscribe_model(&mut self, client_id: ClientId) {
        self.watchers_state.subscribe_model(client_id);
    }

    #[cfg(target_os = "linux")]
    pub(super) fn subscribe_reopening_model(&mut self, client_id: ClientId) -> bool {
        let watch = self
            .reopening_model_watchers
            .entry(client_id)
            .or_insert(ReopeningModelWatch::Offered);
        if *watch == ReopeningModelWatch::Offered {
            return false;
        }
        *watch = ReopeningModelWatch::Observing;
        true
    }

    #[cfg(target_os = "linux")]
    pub(super) fn accept_reopening_model(&mut self, client_id: ClientId) -> bool {
        let Some(watch) = self.reopening_model_watchers.get_mut(&client_id) else {
            return false;
        };
        if *watch == ReopeningModelWatch::Offered {
            *watch = ReopeningModelWatch::Accepted;
        }
        true
    }

    #[cfg(target_os = "linux")]
    pub(super) fn reopening_model_accepted(&self, client_id: ClientId) -> bool {
        matches!(
            self.reopening_model_watchers.get(&client_id),
            Some(ReopeningModelWatch::Accepted | ReopeningModelWatch::Observing)
        )
    }

    #[cfg(target_os = "linux")]
    pub(super) fn observing_reopening_model(&self, client_id: ClientId) -> bool {
        self.reopening_model_watchers.get(&client_id) == Some(&ReopeningModelWatch::Observing)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn forget_reopening_model(&mut self, client_id: ClientId) {
        self.reopening_model_watchers.remove(&client_id);
    }

    /// Subscribes `client_id` to shared-model edges and returns the model.
    ///
    /// Both happen under one lock, so an edit applied between subscribing and
    /// reading cannot fall into a gap: a client either sees it in the model it
    /// is handed or receives it as an edge afterwards, never neither.
    #[cfg(test)]
    pub(crate) fn watch_model(
        &mut self,
        client_id: ClientId,
    ) -> Result<WorkspaceModel, ProtocolError> {
        let model = self.registry()?.model().map_err(model_unavailable)?;
        self.watchers_state.subscribe_model(client_id);
        Ok(model)
    }

    #[cfg(test)]
    pub(crate) fn read_model(&self) -> Result<WorkspaceModel, ProtocolError> {
        self.model
            .as_ref()
            .ok_or_else(missing_registry)?
            .model()
            .map_err(model_unavailable)
    }

    /// Applies one edit and tells every other watcher about it.
    #[cfg(test)]
    pub(crate) fn edit_model(
        &mut self,
        origin: ClientId,
        edit: ModelEdit,
    ) -> Result<WorkspaceModel, ProtocolError> {
        self.edit_model_delta(origin, edit)?;
        self.registry()?.model().map_err(model_unavailable)
    }

    #[cfg(test)]
    pub(crate) fn edit_model_delta(
        &mut self,
        origin: ClientId,
        edit: ModelEdit,
    ) -> Result<crate::workspace_model::delta::EditReceipt, ProtocolError> {
        self.presentation.ensure_view_retention_available(&edit)?;
        let edit = edit
            .canonicalized()
            .map_err(|error| ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false))?;
        if let ModelEdit::SuggestConversationTitle {
            id,
            card,
            expected_revision,
            title,
            source,
        } = &edit
        {
            let expected = self
                .registry()?
                .title_conversation(*id, *card, *expected_revision)
                .map_err(model_unavailable)?;
            self.validate_title_conversation(expected, title, *source)?;
        }
        if matches!(
            &edit,
            ModelEdit::ChangeView {
                change: crate::workspace_model::views::Change::RemoveSource { .. },
                ..
            }
        ) {
            let ModelEdit::ChangeView { operation, .. } = &edit else {
                unreachable!()
            };
            if !self
                .registry()?
                .view_operation_seen(*operation)
                .map_err(model_unavailable)?
            {
                self.validate_view_removal(&edit).map_err(|reason| {
                    ProtocolError::new(ProtocolErrorCode::InvalidRequest, reason.to_string(), false)
                })?;
            }
        }
        let applied = super::workspace::apply_delta(self.registry()?, &edit)?;
        if applied.changed {
            self.announce_model_edit(
                origin,
                applied.receipt.sequence,
                &edit,
                &applied.receipt.effects,
            );
        }
        Ok(applied.receipt)
    }

    /// Checks the resident chat metadata that authorizes an inferred title.
    /// Returns whether the provider explicitly removed its own title, allowing
    /// the canonical fallback to replace that source.
    ///
    /// The workspace writer calls this while it holds SQL writer admission,
    /// after it acquired that admission off the host lock. Keep it free of
    /// registry access: an SQLite wait while HostState is held would stall
    /// terminal delivery and every other daemon request.
    pub(super) fn validate_title_conversation(
        &self,
        expected: crate::chat::Session,
        title: &str,
        source: crate::model::ChannelTitleSource,
    ) -> Result<bool, ProtocolError> {
        let naming = self.title_conversation(&expected)?;
        let cleared = naming.provider_cleared && source == crate::model::ChannelTitleSource::Prompt;
        match naming.title() {
            Some((current, kind)) if current == title && kind == source => Ok(cleared),
            // Older retained helpers and window transcript readers may know an
            // opening the resident hasn't read. A real opening supersedes the
            // provisional title of a conversation without a meaningful prompt yet.
            Some((_, crate::model::ChannelTitleSource::Prompt))
                if source == crate::model::ChannelTitleSource::Prompt
                    && naming
                        .opening
                        .as_ref()
                        .is_some_and(crate::chat::OpeningTitle::provisional) =>
            {
                Ok(false)
            }
            None if source == crate::model::ChannelTitleSource::Prompt => {
                Ok(cleared && title.is_empty())
            }
            _ => Err(Self::stale_title()),
        }
    }

    fn stale_title() -> ProtocolError {
        ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "The conversation's current name or source changed; refresh before suggesting a title",
            false,
        )
    }

    pub(super) fn title_conversation(
        &self,
        expected: &crate::chat::Session,
    ) -> Result<crate::chat::runtime::ConversationNaming, ProtocolError> {
        let actual = self.chats.get(&expected.id).ok_or_else(Self::stale_title)?;
        if expected.proof.as_ref() != Some(self.proof())
            || actual.session().launch.provider != expected.launch.provider
            || actual.session().launch.recipe != expected.launch.recipe
        {
            return Err(Self::stale_title());
        }
        // The request holds workspace writer admission and keeps this
        // resident identity guard through its SQLite commit. Read only current
        // metadata, not Store, history or files; no later workspace edit can
        // overtake the validated commit.
        let naming = actual.handle().conversation_naming().map_err(|reason| {
            let busy = reason == crate::chat::runtime::TitleUnavailable::Busy;
            ProtocolError::new(
                if busy {
                    ProtocolErrorCode::QueueFull
                } else {
                    ProtocolErrorCode::Internal
                },
                if busy {
                    "Conversation metadata is busy; retry the original title suggestion"
                } else {
                    "Conversation metadata is unavailable"
                },
                busy,
            )
        })?;
        // A pane that has not recorded its conversation is identified by its
        // resident chat, as the view writer identifies it, whether or not the
        // provider has reported the conversation yet: Claude reports it only
        // after it reads the first prompt, and a chat shown in no window reads
        // no snapshot, so its pane learns the conversation only when someone
        // opens it. A pane that recorded one names only that conversation.
        if let Some(recorded) = &expected.launch.session_id
            && naming.session.as_ref() != Some(recorded)
        {
            return Err(Self::stale_title());
        }
        Ok(naming)
    }

    #[cfg(test)]
    fn registry(&mut self) -> Result<&mut super::model::Registry, ProtocolError> {
        self.model.as_mut().ok_or_else(missing_registry)
    }

    /// Tells every model watcher except `origin` about an applied edit.
    ///
    /// The edges go through the per-client delivery queue rather than a redraw
    /// broadcast, because a redraw broadcast returns early for a subscriber that
    /// is not visible and a sidebar edge is not a repaint - a hidden window that
    /// missed one would show a channel that no longer exists until it restarted.
    pub(super) fn announce_model_edit(
        &self,
        origin: ClientId,
        sequence: u64,
        edit: &ModelEdit,
        effects: &crate::workspace_model::delta::EditEffects,
    ) {
        announce_model_edit_parts(
            &self.watchers_state,
            &self.history_retirement,
            &self.services,
            origin,
            sequence,
            edit,
            effects,
        );
    }

    /// Tells every observing client except `creator` that a terminal now
    /// exists.
    ///
    /// The creator is excluded because it already holds the descriptor its own
    /// `Spawn` returned; announcing it back would ask every spawning client to
    /// recognise and discard its own work. One descriptor serves the whole
    /// fan-out: a recipient cannot be attached to a terminal that was created
    /// by someone else a moment ago.
    pub(super) fn announce_created(host: &SharedHost, creator: ClientId, terminal_id: TerminalId) {
        if !host.watchers().has_other_terminal_watcher(creator) {
            return;
        }
        let terminal = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            let Some((state, transcript)) = resolve_current_transcript(host, state, terminal_id)
            else {
                return;
            };
            let Ok(mut terminal) = state.descriptor_as(false, terminal_id) else {
                return;
            };
            terminal.transcript = transcript;
            terminal
        };
        host.watchers()
            .announce_terminal_created(creator, &terminal);
    }

    pub(crate) fn unregister_client(&mut self, client_id: ClientId) -> Vec<TerminalHandle> {
        self.terminal_list_cursors.remove(&client_id);
        self.phone_watch.forget(client_id);
        self.services
            .sandbox_approvals()
            .disconnect_client(client_id);
        let mut recheck_history = self
            .chat_resolutions
            .remove(&client_id)
            .is_some_and(|attempt| attempt.is_history());
        self.exited_queue_transfers.remove(client_id);
        self.chat_inventory_transfers.remove(client_id);
        if let Some(presence) = self.watchers_state.disconnect_client(client_id) {
            self.recheck_dropped_window_history(&presence);
            if let Some(notifications) = self.services.notifications() {
                notifications.presence(client_id, None);
            }
        }
        if let Some(notifications) = self.services.notifications() {
            notifications.forget(client_id);
        }
        for receipt in self.chat_handoffs.values_mut() {
            receipt.detach(client_id);
        }
        for (&chat_id, record) in &mut self.chats {
            recheck_history |= record.detach(client_id);
            if !record.has_subscribers()
                && record.session().launch.provider == crate::agent::Provider::Claude
            {
                self.claude_settings.unwatch(chat_id);
            }
        }
        if recheck_history {
            self.recheck_history_readers();
        }
        #[cfg(target_os = "macos")]
        if client_id != super::agent_execution::EXECUTION_CLIENT && !self.chats.is_empty() {
            super::chat::capacity::provider_retirement::wake();
        }
        let newest = self.clients.keys().next_back().copied();
        self.held_followups
            .release_client(client_id, newest.unwrap_or(client_id));
        let handles = self.presentation.disconnect_client(client_id);
        if let Some(delivery) = self.clients.remove(&client_id) {
            delivery.close_after_drain();
        }
        #[cfg(target_os = "linux")]
        self.forget_reopening_model(client_id);
        self.client_standing.disconnect(client_id);
        self.peers.disconnect(client_id);
        self.phone_access.disconnect(client_id);
        handles
    }

    pub(crate) fn attach(
        &mut self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<TerminalDescriptor, ProtocolError> {
        self.ensure_retention_available(&[terminal_id])?;
        // What is left of its console would show as one that merely exited.
        if let Some(held) = self.awaiting_console(terminal_id) {
            return Err(super::recovery_admission::still_held(
                held,
                held.reason.clone(),
            ));
        }
        let handle = self
            .terminals
            .get(&terminal_id)
            .ok_or_else(|| not_found(terminal_id))?
            .handle
            .clone();
        self.presentation
            .attach_existing(client_id, terminal_id, &handle);
        self.descriptor(client_id, terminal_id)
    }

    pub(crate) fn detach(
        &mut self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<(), ProtocolError> {
        self.presentation.detach(client_id, terminal_id)
    }

    #[cfg(test)]
    pub(crate) fn set_visibility(
        &mut self,
        client_id: ClientId,
        terminal_id: TerminalId,
        requested: TerminalVisibility,
    ) -> Result<(), ProtocolError> {
        self.presentation
            .set_visibility(client_id, terminal_id, requested)
    }

    #[cfg(test)]
    pub(crate) fn acknowledge_output(
        &mut self,
        client_id: ClientId,
        terminal_id: TerminalId,
        epoch: u64,
    ) -> Result<(), ProtocolError> {
        self.presentation
            .acknowledge_output(client_id, terminal_id, epoch)
    }

    pub(crate) fn list(&self, client_id: ClientId) -> Vec<TerminalDescriptor> {
        self.terminals
            .keys()
            .filter_map(|&id| self.descriptor(client_id, id).ok())
            .collect()
    }

    /// The terminals a client is shown, with what each descends from. The
    /// daemon's records of a recovery name these, as the updater compares them
    /// with the list it reads as a client.
    pub(crate) fn list_with_lineage(&self, client_id: ClientId) -> Vec<TerminalDescriptor> {
        self.listed_terminals()
            .filter_map(|id| self.descriptor_with_lineage(client_id, id).ok())
            .collect()
    }

    /// Every terminal but what is left of a held agent's console.
    pub(super) fn listed_terminals(&self) -> impl Iterator<Item = TerminalId> {
        self.terminals
            .keys()
            .copied()
            .filter(|&id| self.awaiting_console(id).is_none())
    }

    /// Every terminal or conversation identity this daemon holds, is starting,
    /// adopting or still retiring, in identity order, and every transcript
    /// path those carry. A terminal is reserved in `spawning`, with its
    /// transcript, before its worker opens that file, so a transcript listed
    /// before this is read and named by none of these has no writer here.
    /// Erring towards inclusion only keeps a file one pass longer.
    /// The working directory session `id` was launched in, while the
    /// daemon hosts it.
    pub(crate) fn resident_terminals(&self) -> (Vec<TerminalId>, Vec<PathBuf>) {
        let mut resident: BTreeSet<TerminalId> = self.terminals.keys().copied().collect();
        resident.extend(self.spawning.iter().copied());
        resident.extend(self.startup_custody.iter().copied());
        resident.extend(self.held_originals().map(|(id, _)| id));
        resident.extend(self.held_agents().flat_map(|(id, held)| {
            std::iter::once(id).chain(held.sources.iter().flat_map(|source| {
                std::iter::once(source.id)
                    .chain(source.terminal.as_ref().map(|terminal| terminal.id))
            }))
        }));
        resident.extend(self.handoff_terminals.keys().copied());
        resident.extend(self.terminal_retirements.keys().copied());
        resident.extend(self.publication_pending.keys().copied());
        resident.extend(self.chats.keys().copied());
        resident.extend(self.chat_spawning.all().map(|session| session.id));
        resident.extend(self.chat_handoffs.keys().copied());
        resident.extend(self.chat_close_reservations.keys().copied());
        resident.extend(self.historical_chat_retirements.keys().copied());
        resident.extend(self.native_closing.keys().copied());
        resident.extend(self.native_actor_startups.keys().copied());

        let conversation_transcript = |session: &crate::chat::Session| {
            session
                .terminal
                .as_ref()
                .and_then(|terminal| terminal.transcript_path.clone())
        };
        let mut transcripts: BTreeSet<PathBuf> = self
            .terminals
            .values()
            .filter_map(|record| record.session.transcript_path.clone())
            .collect();
        transcripts.extend(self.spawning_transcripts.values().cloned());
        transcripts.extend(
            self.publication_pending
                .values()
                .filter_map(|pending| pending.source.transcript_path.clone()),
        );
        transcripts.extend(
            self.held_agents()
                .flat_map(|(_, held)| held.sources.iter())
                .filter_map(conversation_transcript),
        );
        transcripts.extend(
            self.chats
                .values()
                .filter_map(|record| conversation_transcript(&record.session())),
        );
        transcripts.extend(self.chat_spawning.all().filter_map(conversation_transcript));
        transcripts.extend(
            self.chat_close_reservations
                .values()
                .flat_map(|removal| [&removal.source, &removal.current])
                .filter_map(conversation_transcript),
        );
        transcripts.extend(
            self.historical_chat_retirements
                .values()
                .filter_map(conversation_transcript),
        );
        transcripts.extend(
            self.chat_handoffs
                .values()
                .flat_map(super::chat::TerminalHandoff::transcript_paths)
                .cloned(),
        );
        (
            resident.into_iter().collect(),
            transcripts.into_iter().collect(),
        )
    }

    /// In-memory descriptor for ownership and continuity checks. Wire replies
    /// resolve transcript file metadata separately.
    pub(crate) fn descriptor(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<TerminalDescriptor, ProtocolError> {
        self.descriptor_as(
            self.presentation.attached(client_id, terminal_id),
            terminal_id,
        )
    }

    pub(super) fn descriptor_with_lineage(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<TerminalDescriptor, ProtocolError> {
        let mut descriptor = self.descriptor(client_id, terminal_id)?;
        let record = &self.terminals[&terminal_id];
        descriptor
            .upgrade_sources
            .clone_from(&record.upgrade_sources);
        descriptor
            .upgrade_relaunches
            .clone_from(&record.upgrade_relaunches);
        Ok(descriptor)
    }

    pub(super) fn terminal_lineage(
        &self,
        token: uuid::Uuid,
        source: &TerminalSession,
    ) -> Result<crate::terminal_ipc::TerminalLineageEvidence, ProtocolError> {
        use crate::terminal_ipc::TerminalLineageEvidence;
        let record = self
            .terminals
            .get(&source.id)
            .filter(|record| record.lineage.is_some_and(|lineage| lineage.token == token))
            .ok_or_else(|| {
                ProtocolError::new(
                    ProtocolErrorCode::NotAdmitted,
                    crate::terminal_ipc::TERMINAL_INVENTORY_CHANGED,
                    true,
                )
            })?;
        let best = |issued| TerminalLineageEvidence::source_match(source, issued);
        let matched = record
            .upgrade_sources
            .iter()
            .filter_map(|issued| best(issued).map(|rank| (rank, issued)))
            .max_by_key(|(rank, _)| *rank)
            .map(|(_, issued)| issued.clone());
        let relaunch = record
            .upgrade_relaunches
            .iter()
            .filter_map(|accepted| best(&accepted.source).map(|rank| (rank, accepted)))
            .filter(|(_, accepted)| accepted.recipe == record.session.launch)
            .max_by_key(|(rank, _)| *rank)
            .map(|(_, accepted)| accepted.clone());
        Ok(TerminalLineageEvidence {
            source: matched,
            relaunch,
        })
    }

    /// Typed recovery projects this already authenticated paired worker before
    /// installing the native-console association. Subscription state does not
    /// grant or remove the worker's current daemon ownership.
    pub(super) fn native_terminal_projection(
        &self,
        id: TerminalId,
    ) -> Result<TerminalSession, String> {
        if self
            .terminals
            .get(&id)
            .is_some_and(|terminal| terminal.handle.is_completed())
        {
            return Err("The native console worker completed".into());
        }
        self.cleanup_terminal_projection(id)
    }

    /// [`Self::native_terminal_projection`] for a cleanup, whose worker may
    /// have completed. The caller proves by its holder's receipt that it did.
    pub(super) fn cleanup_terminal_projection(
        &self,
        id: TerminalId,
    ) -> Result<TerminalSession, String> {
        let terminal = self
            .terminals
            .get(&id)
            .ok_or("The native console worker is unavailable")?;
        let proof = self.proof();
        if !proof.is_complete() {
            return Err("The native console worker's current ownership is unavailable".into());
        }
        let mut current = terminal.session.clone();
        current.continuity = TerminalContinuity::Live {
            host_session_id: proof.host_session_id.clone(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        };
        Ok(current)
    }

    pub(super) fn terminal_options(&self, id: TerminalId) -> Option<TerminalSpawnOptions> {
        self.terminals.get(&id).map(|record| record.options.clone())
    }

    /// The descriptor an observer with attachment state `attached` is owed.
    ///
    /// Attachment is the only per-client input, so a broadcast to observers
    /// that are all unattached by construction can build one descriptor
    /// instead of one per recipient.
    pub(super) fn descriptor_as(
        &self,
        attached: bool,
        terminal_id: TerminalId,
    ) -> Result<TerminalDescriptor, ProtocolError> {
        let record = self
            .terminals
            .get(&terminal_id)
            .ok_or_else(|| not_found(terminal_id))?;
        Ok(self.project_terminal(record, attached, record.handle.is_completed()))
    }

    fn capture_terminal(
        &self,
        record: &TerminalRecord,
        attached: bool,
        completed: bool,
    ) -> DescriptorProjection {
        DescriptorProjection::new(
            self.project_terminal(record, attached, completed),
            &record.handle,
        )
    }

    fn project_terminal(
        &self,
        record: &TerminalRecord,
        attached: bool,
        completed: bool,
    ) -> TerminalDescriptor {
        let mut session = record.session.clone();
        session.continuity = if !completed && attached {
            TerminalContinuity::Live {
                host_session_id: self.proof.host_session_id.clone(),
                boot_id: self.proof.boot_id.clone(),
                host_incarnation: self.proof.host_incarnation.clone(),
            }
        } else if !completed {
            TerminalContinuity::DetachedSameBoot {
                host_session_id: self.proof.host_session_id.clone(),
                boot_id: self.proof.boot_id.clone(),
                host_incarnation: self.proof.host_incarnation.clone(),
            }
        } else {
            TerminalContinuity::RelaunchAvailable {
                recipe: session.launch.clone(),
                last_exit: record
                    .last_exit
                    .as_ref()
                    .or_else(|| record.handle.completed_exit())
                    .cloned(),
            }
        };
        TerminalDescriptor {
            screen_lost_after_crash: record.screen_lost_after_crash,
            session,
            activity: record.handle.activity(),
            agent_activity: record.handle.agent_activity(),
            generation: record.handle.generation(),
            event_sequence: record.event_sequence,
            oldest_event_sequence: record
                .events
                .front()
                .map(|(sequence, _)| *sequence)
                .unwrap_or_else(|| record.event_sequence.saturating_add(1)),
            attached,
            transcript: None,
            upgrade_sources: Vec::new(),
            upgrade_relaunches: Vec::new(),
            lineage: record.lineage,
            title: record.display_title.clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn reserve_spawn(&mut self, terminal_id: TerminalId) -> Result<(), ProtocolError> {
        self.reserve_spawn_for_view(terminal_id, None)
    }

    pub(super) fn retire_terminal(&mut self, terminal_id: TerminalId) -> Option<TerminalRecord> {
        // Every route here proved this worker closed or saw it complete, also
        // when it closed with its chat, so nothing is left to await or hold.
        let handle = self.terminals.get(&terminal_id)?.handle.clone();
        self.startup_closed(terminal_id, &handle);
        let record = self.remove_terminal_record(terminal_id)?;
        if !self.chats.contains_key(&terminal_id) {
            self.record_terminal_record_origin(&record);
        }
        self.startup_custody.retire(&terminal_id);
        self.execution.remove_console_run_read(terminal_id);
        // A long-lived resident can outlast the bounded publication history.
        // Retain this actual departing worker before absence becomes visible.
        self.published_terminal_workers
            .observe(terminal_id, record.handle.execution_instance());
        self.retired_terminals.insert(terminal_id);
        // Retire the presentation worker before retiring notifications so
        // lock-free activity observers see worker absence ahead of the FIFO
        // notification-retire message.
        self.presentation.retire_worker(terminal_id);
        if let Some(notifications) = self.services.notifications() {
            notifications.retire(terminal_id);
        }
        if let Some(courier) = self.services.mailbox() {
            courier.wake();
        }
        if let Some(titles) = self.services.channel_titles() {
            titles.offer(super::workspace::titles::Target::Terminal(terminal_id));
        }
        Some(record)
    }

    #[cfg(test)]
    fn reserve_spawn_for_view(
        &mut self,
        terminal_id: TerminalId,
        paired: Option<&TerminalSession>,
    ) -> Result<(), ProtocolError> {
        self.reserve_spawn_for_view_reserved(terminal_id, paired, None, None, None, false)
    }

    /// A reservation for a spawn of `terminal`, checked as a real one is.
    #[cfg(test)]
    pub(crate) fn reserve_spawn_of(
        &mut self,
        terminal: &TerminalSession,
    ) -> Result<(), ProtocolError> {
        self.reserve_spawn_for_view_reserved(terminal.id, None, None, None, Some(terminal), false)
    }

    /// Reserves `terminal_id` for a spawn whose worker will open `transcript`.
    /// The transcript is held with the reservation, so the resident census
    /// names it before the worker creates the file.
    fn reserve_spawn_for_view_reserved(
        &mut self,
        terminal_id: TerminalId,
        paired: Option<&TerminalSession>,
        transition: Option<&super::chat::TerminalViewReservation<'_>>,
        transcript: Option<&std::path::Path>,
        spawned: Option<&TerminalSession>,
        adopting: bool,
    ) -> Result<(), ProtocolError> {
        let owns_transition = transition.is_some_and(|transition| {
            paired.is_some_and(|source| source.id == terminal_id)
                && transition.authorizes(self, terminal_id)
        });
        if transition.is_some() && !owns_transition {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "The reserved native attachment changed before opening its CLI view",
                true,
            ));
        }
        if self.shutting_down() {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "the cagents daemon is shutting down",
                true,
            ));
        }
        if self.retained_terminal_close_conflicts(terminal_id, spawned) {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "This terminal's conversation is closing. Try again after Close finishes.",
                true,
            ));
        }
        let local_startups = self
            .native_actor_startups
            .values()
            .filter_map(super::chat::retained_actor::Startup::local_source);
        if (self.chat_spawning.contains_key(&terminal_id) && !owns_transition)
            || local_startups.clone().any(|source| {
                source.id == terminal_id
                    || source
                        .terminal
                        .as_ref()
                        .is_some_and(|paired| paired.id == terminal_id)
            })
            || self.chats.get(&terminal_id).is_some_and(|record| {
                record.handle().owns_work()
                    && !paired.is_some_and(|terminal| {
                        record.accepts_execution_console(terminal)
                            || (record.returning_terminal()
                                && record.session().launch.provider
                                    == crate::agent::Provider::Codex)
                    })
            })
        {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalAlreadyExists,
                "Native chat still owns this session; explicitly close it before CLI handoff",
                false,
            ));
        }
        // A Codex CLI on a conversation another pane has claimed would be a
        // second writer of it, and a Close of that pane proves none can start
        // while it reads (see `settle_lost_execution`). A pane's own claim
        // covers its terminal view, its paired console and the terminal it
        // is returning to. Adopting a holder launches nothing, and a reader's
        // claim writes nothing.
        let handoff = self.handoff_terminals.get(&terminal_id);
        if let Some(spawned) = spawned.filter(|_| !adopting)
            && self
                .chat_spawning
                .owners()
                .chain(local_startups)
                .any(|claim| {
                    claim.id != terminal_id
                        && Some(&claim.id) != handoff
                        && claim
                            .terminal
                            .as_ref()
                            .is_none_or(|terminal| terminal.id != terminal_id)
                        && claim.launch.provider == crate::agent::Provider::Codex
                        && claim
                            .launch
                            .session_id
                            .as_deref()
                            .is_some_and(|conversation| {
                                super::chat::terminal_runs_codex_conversation(spawned, conversation)
                            })
                })
        {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "This conversation is starting or closing elsewhere in Cagents; open it in a terminal once that finishes",
                true,
            ));
        }
        if let Some(spawned) = spawned.filter(|_| !adopting) {
            super::recovery_admission::admit_launch(self, &spawned.launch)?;
        }
        if self.terminals.len() + self.spawning.len() >= MAX_TERMINALS {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "the cagents daemon reached its terminal limit",
                true,
            ));
        }
        if self.terminals.contains_key(&terminal_id) || !self.spawning.insert(terminal_id) {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalAlreadyExists,
                format!("terminal {terminal_id} already exists"),
                false,
            ));
        }
        if let Some(transcript) = transcript {
            self.spawning_transcripts
                .insert(terminal_id, transcript.to_owned());
        }
        if let Some(spawned) = spawned {
            if spawned.predecessor.is_some() || spawned.recovery_origin.is_some() {
                self.published_terminal_workers.invalidate_absence();
            }
            self.spawning_terminals.insert(terminal_id, spawned.clone());
        }
        self.inventory_changed();
        Ok(())
    }

    /// Whether any of `sessions` runs, or is starting or handing off, here.
    /// A successor joins a lineage only when none of its members does. A
    /// terminal counts until its teardown completes, as long as its authority
    /// can still act.
    pub(super) fn any_live(&self, sessions: &[TerminalId]) -> bool {
        sessions.iter().any(|id| self.is_live(id))
    }

    /// Whether any of `sessions` other than `predecessor` is live, for a
    /// successor whose start has itself proved `predecessor` stopped.
    pub(super) fn any_other_live(&self, sessions: &[TerminalId], predecessor: TerminalId) -> bool {
        sessions
            .iter()
            .any(|id| *id != predecessor && self.is_live(id))
    }

    pub(super) fn is_live(&self, id: &TerminalId) -> bool {
        self.chat_spawning.contains_key(id) || self.is_live_without_chat_reservation(id)
    }

    /// Whether the terminal `id` itself runs here. An agent's console has the
    /// ID of its conversation, which can run, or be closed, without it.
    pub(super) fn terminal_is_live(&self, id: &TerminalId) -> bool {
        self.terminals
            .get(id)
            .is_some_and(|record| record.running || !record.handle.is_completed())
            || self.spawning.contains(id)
    }

    pub(super) fn is_live_without_chat_reservation(&self, id: &TerminalId) -> bool {
        self.terminal_is_live(id)
            || self
                .chats
                .get(id)
                .is_some_and(|record| record.handle().owns_work() || record.returning_terminal())
            || self.chat_handoffs.contains_key(id)
            || self.native_actor_startups.contains_key(id)
            || self.native_closing.contains_key(id)
            || self.historical_chat_retirements.contains_key(id)
    }

    /// A terminal still spawning that will run Codex's CLI on
    /// `conversation`.
    pub(super) fn spawning_codex_conversation(&self, conversation: &str) -> Option<TerminalId> {
        self.spawning_terminals
            .iter()
            .find(|(_, terminal)| {
                super::chat::terminal_runs_codex_conversation(terminal, conversation)
            })
            .map(|(id, _)| *id)
    }

    pub(crate) fn cancel_spawn(&mut self, terminal_id: TerminalId) {
        self.browser_logins_spawning.remove(&terminal_id);
        self.spawning_transcripts.remove(&terminal_id);
        self.spawning_terminals.remove(&terminal_id);
        if self.spawning.remove(&terminal_id) {
            self.inventory_changed();
        }
    }

    fn reserve_browser_login(&mut self, terminal_id: TerminalId) -> Result<(), ProtocolError> {
        if !self.browser_logins_spawning.is_empty()
            || self.terminals.values().any(|record| {
                crate::account::login::is_codex_browser(&record.session.launch)
                    && !record.handle.is_completed()
            })
        {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                crate::account::login::BUSY,
                false,
            ));
        }
        self.browser_logins_spawning.insert(terminal_id);
        Ok(())
    }

    /// Records that a restored terminal continues `source`, so clients that
    /// still hold the previous daemon's session find it again.
    fn adopt_upgrade_lineage(
        &mut self,
        source: &TerminalSession,
        previous_sources: &[TerminalSession],
        relaunches: &[crate::terminal_ipc::UpgradeRelaunch],
    ) -> Result<(), ProtocolError> {
        // Source-scoped lookups address the current row by the stable terminal ID.
        if previous_sources
            .iter()
            .any(|previous| previous.id != source.id)
            || relaunches
                .iter()
                .any(|accepted| accepted.source.id != source.id)
        {
            return Err(upgrade_error("Terminal lineage names another terminal"));
        }
        let record = self
            .terminals
            .get_mut(&source.id)
            .ok_or_else(|| not_found(source.id))?;
        let mut sources = previous_sources.to_vec();
        sources.push(source.clone());
        let lineage = crate::terminal_ipc::TerminalLineage::from_history(
            uuid::Uuid::new_v4(),
            &sources,
            relaunches,
        )
        .map_err(|error| upgrade_error(error.to_string()))?;
        record.lineage = Some(lineage);
        record.upgrade_sources = sources;
        record.upgrade_relaunches = relaunches.to_vec();
        self.inventory_changed();
        self.detach(0, source.id)
    }

    /// Records what an installed worker inherits from the holder it adopted:
    /// its lineage, whether the screen was lost, and the conversation's
    /// resume hint. Runs whether or not its source publication succeeded, so
    /// an original kept for recovery still resolves by every earlier source.
    fn record_adopted_original(
        &mut self,
        recovery: &crate::terminal::holder::Recovery,
        screen_lost: bool,
        resume_hint: Option<&str>,
    ) -> Result<(), ProtocolError> {
        let record = self
            .terminals
            .get_mut(&recovery.source.id)
            .ok_or_else(|| not_found(recovery.source.id))?;
        record.screen_lost_after_crash = screen_lost;
        // The worker learns a conversation's identity only from output it
        // sees, which the previous daemon already saw.
        if let Some(hint) = resume_hint
            && record.set_resume_hint(Some(hint))
        {
            let handle = record.handle.clone();
            self.presentation
                .set_resume_hint(recovery.source.id, &handle, Some(hint.to_owned()));
            if let Some(updates) = self.services.terminal_metadata() {
                updates.offer(recovery.source.id);
            }
        }
        self.adopt_upgrade_lineage(
            &recovery.source,
            &recovery.previous_sources,
            &recovery.relaunches,
        )
    }

    #[cfg(test)]
    pub(crate) fn finish_spawn(
        &mut self,
        client_id: ClientId,
        session: TerminalSession,
        handle: TerminalHandle,
        initially_visible: bool,
    ) -> Result<TerminalDescriptor, ProtocolError> {
        self.finish_spawn_with_execution(
            super::model::terminal_sources::PublishedTerminal::fixture(),
            client_id,
            session,
            handle,
            initially_visible,
            None,
            None,
        )
    }

    #[cfg(test)]
    fn finish_spawn_with_execution(
        &mut self,
        _published: super::model::terminal_sources::PublishedTerminal,
        client_id: ClientId,
        session: TerminalSession,
        handle: TerminalHandle,
        initially_visible: bool,
        execution_recipe: Option<crate::model::LaunchRecipe>,
        execution_environment: Option<crate::terminal_ipc::ChatExecutionEnvironment>,
    ) -> Result<TerminalDescriptor, ProtocolError> {
        let id = session.id;
        let instance = handle.execution_instance();
        let launched_ceiling =
            crate::agent_execution::permission::Ceiling::terminal_launch_snapshot(&session.launch);
        self.install_startup_parent(
            Some(client_id),
            session,
            handle,
            initially_visible,
            execution_recipe,
            execution_environment,
            launched_ceiling,
        )?;
        let descriptor = self.descriptor(client_id, id)?;
        self.published_terminal_workers.observe(id, instance);
        self.presentation.lock().rearm_output(client_id, id);
        self.publish_worker(client_id, id);
        Ok(descriptor)
    }

    /// Installs a starting terminal's worker, attaching `subscriber` hidden
    /// when the request came from a client that will present it.
    fn install_startup_parent(
        &mut self,
        subscriber: Option<ClientId>,
        mut session: TerminalSession,
        handle: TerminalHandle,
        initially_visible: bool,
        execution_recipe: Option<crate::model::LaunchRecipe>,
        execution_environment: Option<crate::terminal_ipc::ChatExecutionEnvironment>,
        launched_ceiling: Option<crate::agent_execution::permission::Ceiling>,
    ) -> Result<(), ProtocolError> {
        let terminal_id = session.id;
        self.cancel_spawn(terminal_id);
        if self.shutting_down() {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "the cagents daemon accepted shutdown while this terminal was spawning",
                false,
            ));
        }
        if !handle.was_adopted() {
            session.resume_hint =
                crate::model::agent_recovery::observed_hint_from_launch(&session.launch);
        }
        self.inventory_changed();
        self.retired_terminals.remove(&terminal_id);
        self.terminal_completions.watch(terminal_id, &handle);
        self.terminals.insert(
            terminal_id,
            TerminalRecord {
                screen_lost_after_crash: false,
                session,
                chat_handoff: None,
                handle,
                options: TerminalSpawnOptions::default(),
                execution_environment,
                execution_recipe,
                lineage: None,
                upgrade_sources: Vec::new(),
                upgrade_relaunches: Vec::new(),
                running: true,
                completion_observed: false,
                last_exit: None,
                event_sequence: 0,
                events: VecDeque::new(),
                conversation_title: None,
                display_title: None,
                working_directory: None,
                agent_provider: None,
                last_agent: None,
                agent_titled: false,
                launched_ceiling,
            },
        );
        // This is the live terminal even if saving its pane fails later.
        if let Some(courier) = self.services.mailbox() {
            courier.wake();
        }
        let Some(client_id) = subscriber else {
            return Ok(());
        };
        let visibility = if initially_visible {
            TerminalVisibility::Visible
        } else {
            TerminalVisibility::Hidden
        };
        self.presentation
            .attach_on_spawn(client_id, terminal_id, visibility);
        Ok(())
    }

    #[cfg(test)]
    fn attached_terminal(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<&TerminalRecord, ProtocolError> {
        if !self.presentation.attached(client_id, terminal_id) {
            return Err(ProtocolError::new(
                ProtocolErrorCode::PermissionDenied,
                format!("client is not attached to terminal {terminal_id}"),
                false,
            ));
        }
        self.terminals
            .get(&terminal_id)
            .ok_or_else(|| not_found(terminal_id))
    }

    #[cfg(test)]
    pub(crate) fn handle(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<TerminalHandle, ProtocolError> {
        let record = self.attached_terminal(client_id, terminal_id)?;
        if !record.running {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                format!("terminal {terminal_id} has exited and can only be relaunched"),
                true,
            ));
        }
        Ok(record.handle.clone())
    }

    /// A retained final grid can gain or lose UI focus after its process exits.
    /// Presentation and input still belong to a PTY held by descendants, even
    /// after its original process no longer grants process-control authority.
    #[cfg(test)]
    pub(crate) fn surface_handle(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<TerminalHandle, ProtocolError> {
        self.presentation.surface_handle(client_id, terminal_id)
    }

    /// Read-only history and presentation remain available after PTY teardown.
    #[cfg(test)]
    pub(crate) fn history_handle(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<TerminalHandle, ProtocolError> {
        self.presentation.history_handle(client_id, terminal_id)
    }

    #[cfg(test)]
    pub(crate) fn focus_handle(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<Option<TerminalHandle>, ProtocolError> {
        let record = self.attached_terminal(client_id, terminal_id)?;
        Ok((!record.handle.is_completed()).then(|| record.handle.clone()))
    }

    /// Releasing presentation credit is not a process mutation. A shell's exit
    /// does not imply PTY EOF: descendants may still be producing output.
    /// Return the handle; acknowledgment may synchronously wake the host and
    /// must be performed by the caller after releasing the host lock.
    #[cfg(test)]
    pub(crate) fn redraw_ack_handle(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
        generation: u64,
    ) -> Result<TerminalHandle, ProtocolError> {
        self.presentation
            .redraw_ack_handle(client_id, terminal_id, generation)
    }

    pub(crate) fn replay_events(
        &self,
        terminal_id: TerminalId,
        after_sequence: u64,
    ) -> Result<Vec<(u64, WireTerminalEvent)>, ProtocolError> {
        let record = self
            .terminals
            .get(&terminal_id)
            .ok_or_else(|| not_found(terminal_id))?;
        let title = record
            .conversation_title
            .iter()
            .filter(|(sequence, _)| {
                *sequence > after_sequence
                    && record
                        .events
                        .front()
                        .is_none_or(|(first, _)| sequence < first)
            })
            .map(|(sequence, title)| {
                (
                    *sequence,
                    WireTerminalEvent::ConversationTitleChanged {
                        title: title.clone(),
                    },
                )
            });
        let events = record
            .events
            .iter()
            .filter(|(sequence, _)| *sequence > after_sequence)
            .cloned();
        let cwd = record
            .working_directory
            .iter()
            .filter(|(sequence, _)| {
                *sequence > after_sequence
                    && record
                        .events
                        .front()
                        .is_none_or(|(first, _)| sequence < first)
            })
            .map(|(sequence, path)| {
                (
                    *sequence,
                    WireTerminalEvent::WorkingDirectoryChanged { path: path.clone() },
                )
            });
        let mut replay: Vec<_> = title.chain(cwd).chain(events).collect();
        replay.sort_by_key(|(sequence, _)| *sequence);
        Ok(replay)
    }

    /// Whether a chat or terminal is on its way that no listing shows yet.
    pub(super) fn is_starting_sessions(&self) -> bool {
        !self.spawning.is_empty() || !self.chat_spawning.is_empty()
    }

    fn inventory_count(&mut self) -> u64 {
        self.settle_returning_chats();
        let mut count = (self.spawning.len() + self.chat_spawning.len()) as u64;
        let mut completed = 0;
        for record in self.chats.values_mut() {
            if !record.completion_observed
                && !record.handle().owns_work()
                && !record.returning_terminal()
            {
                record.completion_observed = true;
                completed += 1;
            }
            if !record.completion_observed {
                count += 1;
            }
        }
        for record in self.terminals.values_mut() {
            if !record.completion_observed && record.handle.is_completed() {
                record.completion_observed = true;
                completed += 1;
            }
            if !record.completion_observed {
                count += 1;
            }
        }
        if completed != 0 {
            self.inventory_generation += completed;
            self.tally_updates.notify_one();
        }
        count
    }

    pub(crate) fn shutdown_preflight(
        &mut self,
        now: Instant,
    ) -> Result<ShutdownPreflight, ShutdownOutcome> {
        if self.shutting_down() {
            return Err(ShutdownOutcome::AlreadyShuttingDown);
        }
        if self.shutdown_capabilities.len() == MAX_SHUTDOWN_CAPABILITIES {
            self.shutdown_capabilities.pop_front();
        }
        let live_terminals = self.inventory_count();
        let (background_subagents, background_identity) = self.background_impact();
        let capability = ShutdownCapability {
            proof: (*self.proof).clone(),
            token: uuid::Uuid::new_v4().to_string(),
            inventory_generation: self.inventory_generation,
            live_terminals,
            background_subagents,
            background_identity,
            expires_at_unix_ms: unix_time_ms() + SHUTDOWN_CONFIRMATION_TTL.as_millis() as i64,
        };
        self.shutdown_capabilities
            .push_back((capability.clone(), now + SHUTDOWN_CONFIRMATION_TTL));
        Ok(ShutdownPreflight { capability })
    }

    fn background_impact(&self) -> (u64, String) {
        use sha2::{Digest, Sha256};
        let mut tasks: Vec<_> = self
            .chats
            .iter()
            .filter(|(_, record)| record.handle().owns_work())
            .flat_map(|(&session, record)| {
                record
                    .handle()
                    .background_subagents()
                    .into_iter()
                    .map(move |id| (session, id))
            })
            .collect();
        tasks.sort_unstable();
        let mut digest = Sha256::new();
        for (session, task) in &tasks {
            // Session IDs have a fixed UUID spelling. Length-prefix task IDs
            // so provider-controlled separators cannot alias another task.
            digest.update(session.to_string().as_bytes());
            digest.update((task.len() as u64).to_le_bytes());
            digest.update(task.as_bytes());
        }
        let identity = crate::digest::hex(&digest.finalize());
        (tasks.len() as u64, identity)
    }

    /// The commands agents run in the background, which a stop would end. A
    /// chat whose provider has ended runs none, whatever it last reported.
    pub(super) fn running_commands(&self) -> Vec<crate::chat::running_commands::Running> {
        self.chats
            .iter()
            .filter(|(_, record)| record.handle().owns_work())
            .filter_map(|(&session, record)| {
                let commands = record.handle().background_commands();
                (!commands.is_empty())
                    .then_some(crate::chat::running_commands::Running { session, commands })
            })
            .collect()
    }

    /// A failed in-process launch can still own a provider without a resident
    /// chat. Neither shutdown nor an upgrade checkpoint carries its context.
    pub(super) fn has_local_startup_cleanup(&self) -> bool {
        self.native_actor_startups
            .values()
            .any(|startup| startup.local_source().is_some())
    }

    fn validate_upgrade_capability(
        &mut self,
        capability: &ShutdownCapability,
        now: Instant,
    ) -> Result<(), String> {
        let count = self.inventory_count();
        if self.shutting_down() {
            return Err("Daemon is already shutting down".into());
        }
        if !self.terminal_retirements.is_empty() {
            return Err("Terminal retirement is not confirmed; retry after cleanup settles or explicitly close the retained result".into());
        }
        if capability.proof != *self.proof {
            return Err("Daemon changed; obtain a new upgrade preflight".into());
        }
        let Some((stored, deadline)) = self
            .shutdown_capabilities
            .iter()
            .find(|(stored, _)| stored.token == capability.token)
        else {
            return Err("Invalid upgrade capability; obtain a new preflight".into());
        };
        if stored != capability || now >= *deadline {
            return Err("Invalid or expired upgrade capability; obtain a new preflight".into());
        }
        if capability.inventory_generation != self.inventory_generation
            || capability.live_terminals != count
            || (
                capability.background_subagents,
                capability.background_identity.clone(),
            ) != self.background_impact()
        {
            return Err(INVENTORY_CHANGED.into());
        }
        if self.is_starting_sessions() {
            return Err(
                "Sessions are still starting; wait for reservations to settle and retry".into(),
            );
        }
        if self.has_local_startup_cleanup() {
            return Err(LOCAL_STARTUP_CLEANUP_MESSAGE.into());
        }
        // This observes only already-published external custody. A worker or
        // join lane can publish later without taking control_gate; this is not
        // an exit-wide absence fence. Both prepare and commit validate here.
        if crate::daemon::child_reaper::has_retained_ownership() {
            return Err(RETAINED_CHILD_CLEANUP_MESSAGE.into());
        }
        Ok(())
    }

    /// Call under the host lock: the predicate and spawn fence are indivisible.
    pub(crate) fn shutdown(
        &mut self,
        operation: ShutdownOperation,
        now: Instant,
    ) -> ShutdownOutcome {
        let count = self.inventory_count();
        let retry = self.ordinary_exit_cleanup_failed()
            && matches!(operation, ShutdownOperation::Stop { .. });
        if let ShutdownOperation::Stop { require_empty, .. } = operation
            && !retry
            && (!self.chat_spawning.is_empty()
                || self
                    .chats
                    .values()
                    .any(|record| record.handle().owns_work() || record.returning_terminal()))
        {
            // Native chats own work, so this stop is refused for confirmation,
            // not because the caller demanded an empty daemon. Reporting
            // `EmptyRequired` for a plain `cagents daemon stop` told the user
            // they had asked for something they never asked for.
            return if require_empty {
                ShutdownOutcome::EmptyRequired {
                    current_count: count,
                }
            } else {
                ShutdownOutcome::ConfirmationRequired {
                    current_count: count,
                }
            };
        }
        let mut confirmed = false;
        let (require_empty, expected_generation) = match operation {
            ShutdownOperation::Stop {
                require_empty,
                expected_generation,
            } => (require_empty, expected_generation),
            ShutdownOperation::Confirm { capability } => {
                if capability.proof != *self.proof {
                    return ShutdownOutcome::DaemonRestarted;
                }
                let Some((stored, deadline)) = self
                    .shutdown_capabilities
                    .iter()
                    .find(|(stored, _)| stored.token == capability.token)
                else {
                    return ShutdownOutcome::InvalidCapability;
                };
                if stored != &capability {
                    return ShutdownOutcome::InvalidCapability;
                }
                if now >= *deadline {
                    return ShutdownOutcome::Expired;
                }
                if (
                    capability.background_subagents,
                    capability.background_identity.clone(),
                ) != self.background_impact()
                {
                    return ShutdownOutcome::InventoryChanged {
                        current_count: count,
                    };
                }
                confirmed = true;
                (false, Some(capability.inventory_generation))
            }
            ShutdownOperation::Preflight => return ShutdownOutcome::InvalidCapability,
        };
        if self.shutting_down() && !retry {
            return ShutdownOutcome::AlreadyShuttingDown;
        }
        if expected_generation.is_some_and(|generation| generation != self.inventory_generation) {
            return ShutdownOutcome::InventoryChanged {
                current_count: count,
            };
        }
        if require_empty && count != 0 {
            return ShutdownOutcome::EmptyRequired {
                current_count: count,
            };
        }
        if retry {
            self.retry_failed_ordinary_exit_cleanup();
        }
        if confirmed && let Some(unfinished) = self.services.unfinished() {
            unfinished.exit_confirmed();
        }
        self.begin_shutdown();
        ShutdownOutcome::Accepted {
            live_terminals_before: count,
            termination_requested: true,
        }
    }

    pub(super) fn shutting_down(&self) -> bool {
        self.lifecycle.shutting_down()
    }

    #[cfg(test)]
    pub(super) fn set_shutting_down(&mut self, value: bool) {
        self.lifecycle.set_shutting_down(value);
    }

    #[cfg(test)]
    pub(super) fn set_shutdown_requested(&mut self, value: bool) {
        self.lifecycle.set_shutdown_requested(value);
    }

    fn begin_shutdown(&mut self) {
        self.lifecycle.set_shutting_down(true);
        if let Some(unfinished) = self.services.unfinished() {
            unfinished.exiting();
        }
        self.claude_settings.clear();
        self.shutdown_signal.send_replace(());
        self.mail_posted.notify();
        self.services.sandbox_approvals().withdraw_all();
    }

    /// Check and subscribe under the same lock. A shutdown between subscribing
    /// and the first poll remains visible, even if startup recovery reopens.
    pub(super) fn watch_shutdown(&self) -> Result<tokio::sync::watch::Receiver<()>, ProtocolError> {
        if self.shutting_down() {
            return Err(ProtocolError::daemon_shutdown_committed());
        }
        Ok(self.shutdown_signal.subscribe())
    }

    pub(super) fn begin_ordinary_exit_control(&mut self) {
        self.lifecycle.begin_ordinary_exit_control();
        self.begin_shutdown();
    }

    pub(super) fn ordinary_exit_admitted(&self) -> bool {
        self.lifecycle.snapshot().ordinary_exit_admitted()
    }

    pub(super) fn begin_ordinary_exit_cleanup(&mut self) {
        self.lifecycle.begin_ordinary_exit_cleanup();
        self.begin_shutdown();
    }

    pub(super) fn ordinary_exit_cleanup_pending(&self) -> bool {
        self.lifecycle.snapshot().ordinary_exit_cleanup_pending()
    }

    pub(super) fn fail_ordinary_exit_cleanup(&mut self, failed_attempts: u8) {
        self.lifecycle
            .set_ordinary_exit_cleanup_failure(Some(failed_attempts));
    }

    pub(super) fn ordinary_exit_cleanup_failed(&self) -> bool {
        self.lifecycle.ordinary_exit_cleanup_failure().is_some()
    }

    pub(super) fn retry_failed_ordinary_exit_cleanup(&mut self) {
        if self.ordinary_exit_cleanup_failed() && !self.ordinary_exit_cleanup_retry {
            self.ordinary_exit_cleanup_retry = true;
            crate::daemon::wake();
        }
    }

    pub(super) fn take_ordinary_exit_cleanup_retry(&mut self) -> bool {
        std::mem::take(&mut self.ordinary_exit_cleanup_retry)
    }

    pub(super) fn begin_ordinary_exit_cleanup_attempt(&mut self) {
        self.lifecycle.set_ordinary_exit_cleanup_failure(None);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn publishing_startup(&self) -> bool {
        self.lifecycle.publishing_startup()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn set_publishing_startup(&mut self, value: bool) {
        self.lifecycle.set_publishing_startup(value);
    }

    #[cfg(target_os = "macos")]
    fn set_parked_update(&mut self, update: ParkedUpdate) {
        let promotions = update.promotions.len() as u64;
        self.parked_update = Some(update);
        self.lifecycle
            .set_parked_update_promotions(Some(promotions));
    }

    #[cfg(target_os = "macos")]
    fn sync_parked_update_lifecycle(&self) {
        self.lifecycle.set_parked_update_promotions(
            self.parked_update
                .as_ref()
                .map(|update| update.promotions.len() as u64),
        );
    }

    /// Called only after the exit caller holds the core's sealed absence
    /// proof. Includes clients registered during the pending cleanup interval.
    pub(super) fn close_ordinary_exit_registration(&mut self) -> Vec<Arc<DeliveryQueue>> {
        self.lifecycle.close_ordinary_exit_registration();
        self.clients.values().cloned().collect()
    }

    pub(super) fn begin_custody_reply(&mut self, client: ClientId) -> Result<(), ProtocolError> {
        if self
            .lifecycle
            .snapshot()
            .ordinary_exit_registration_closed()
        {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "Ordinary daemon exit has sealed child cleanup and client delivery",
                false,
            ));
        }
        if !self.custody_replies.insert(client) {
            return Err(ProtocolError::new(
                ProtocolErrorCode::Internal,
                "This connection already holds a start or Close reply",
                false,
            ));
        }
        Ok(())
    }

    pub(super) fn finish_custody_reply(&mut self, client: ClientId) {
        if self.custody_replies.remove(&client) && self.ordinary_exit_cleanup_pending() {
            crate::daemon::wake();
        }
    }

    pub(super) fn ordinary_exit_cleanup_blocked(&self) -> bool {
        self.startup_blocks_shutdown()
            || !self.custody_replies.is_empty()
            || !self.terminal_retirements.is_empty()
    }

    pub(super) fn startup_recovery(&self) -> Option<&str> {
        self.failed_recovery().or_else(|| {
            (self.startup_custody.awaiting() != 0)
                .then_some("Original terminal ownership is awaiting its startup outcome")
        })
    }

    /// Why this daemon's recovery failed as a whole. Unlike
    /// [`Self::startup_recovery`], this leaves out originals that are only
    /// being adopted, since each one's outcome is its own.
    pub(super) fn failed_recovery(&self) -> Option<&str> {
        #[cfg(debug_assertions)]
        if let Some(held) = self.lifecycle.fixture_recovery() {
            return Some(held.detail());
        }
        self.startup_recovery.as_deref()
    }

    /// Whether the session `id` was taken up, though others still are being. A
    /// recovery that failed as a whole holds that one too.
    pub(super) fn is_back(&self, id: TerminalId) -> bool {
        self.failed_recovery().is_none()
            && (self.terminals.contains_key(&id) || self.chats.contains_key(&id))
            && !self.startup_custody_contains(id)
    }

    /// Whether a terminal this daemon was asked to start runs, or may yet.
    pub(super) fn may_still_run(&self, id: TerminalId) -> bool {
        self.terminals
            .get(&id)
            .is_some_and(|record| !record.handle.is_completed())
            || self
                .publication_pending
                .get(&id)
                .is_some_and(|pending| !pending.handle.is_completed())
            || self.spawning.contains(&id)
            || self.startup_custody_contains(id)
    }

    /// Whether a window shows the terminal `id`.
    pub(super) fn terminal_is_shown(&self, id: TerminalId) -> bool {
        self.presentation.has_subscribers(id)
    }

    /// Stops the chats waiting for a terminal that has since ended from
    /// waiting on.
    pub(super) fn settle_returning_chats(&mut self) {
        let ended = self
            .chats
            .iter()
            .filter(|(_, record)| {
                record
                    .returning_to()
                    .is_some_and(|terminal| !self.may_still_run(terminal))
            })
            .map(|(chat, _)| *chat)
            .collect::<Vec<_>>();
        for chat in ended {
            if let Some(record) = self.chats.get_mut(&chat) {
                record.set_returning_terminal(false);
            }
        }
    }

    pub(super) fn may_restore_session_notice(&self, id: TerminalId) -> bool {
        self.terminals.contains_key(&id)
            || self.chats.contains_key(&id)
            || self.spawning.contains(&id)
            || self.chat_spawning.contains_key(&id)
            || self.handoff_terminals.contains_key(&id)
            || self.chat_handoffs.contains_key(&id)
            || self.native_closing.contains_key(&id)
            || self.native_actor_startups.contains_key(&id)
            || self.startup_custody_contains(id)
            || self
                .upgrade_chats
                .values()
                .flatten()
                .any(|source| source.source.id == id)
    }

    pub(super) fn startup_custody_contains(&self, id: TerminalId) -> bool {
        self.startup_custody.contains(&id)
    }

    /// Why the terminal `id` is held by itself, when only its own restore
    /// failed.
    pub(super) fn original_hold(&self, id: TerminalId) -> Option<&str> {
        let reason = self.startup_custody.held.get(&id)?;
        self.needs_close(id).then_some(reason.as_str())
    }

    /// The hold on `id` alone, whether as a terminal or as an agent.
    pub(super) fn hold_on(&self, id: TerminalId) -> Option<Hold<'_>> {
        self.original_hold(id)
            .map(|reason| Hold::Terminal { id, reason })
            .or_else(|| self.held_agent(id).map(Hold::Agent))
    }

    /// Whether a held original still owes its Close: one that exited with its
    /// outcome known does not.
    fn needs_close(&self, id: TerminalId) -> bool {
        self.startup_custody.contains(&id)
            || self
                .terminals
                .get(&id)
                .is_some_and(|record| !record.handle.is_completed())
    }

    /// The originals held by themselves that still need their Close.
    pub(super) fn held_originals(&self) -> impl Iterator<Item = (TerminalId, &str)> {
        self.startup_custody
            .held
            .iter()
            .filter(|(id, _)| self.needs_close(**id))
            .map(|(id, reason)| (*id, reason.as_str()))
    }

    /// The agents held by themselves until their console reconnects.
    pub(super) fn held_agents(&self) -> impl Iterator<Item = (TerminalId, &HeldAgent)> {
        self.startup_custody
            .agents
            .iter()
            .map(|(id, held)| (*id, held))
    }

    pub(super) fn held_agent(&self, id: TerminalId) -> Option<&HeldAgent> {
        self.startup_custody.agents.get(&id)
    }

    /// The agent held under `id` whose console has yet to reconnect. One
    /// attached to be closed no longer waits for it: it is recovered as any
    /// unfinished close is.
    pub(super) fn awaiting_console(&self, id: TerminalId) -> Option<&HeldAgent> {
        self.held_agent(id)
            .filter(|_| !self.chats.contains_key(&id))
    }

    /// Holds one original whose own restore failed, and nothing else: what
    /// became of it is unknown, but every other restore is unaffected.
    pub(super) fn hold_original(&mut self, id: TerminalId, reason: String) {
        self.startup_custody.hold(id, reason);
        self.held_by_itself();
    }

    /// Holds one agent whose console could not reconnect, and nothing else:
    /// its provider and accepted work stay owned by its helper.
    pub(super) fn hold_agent(&mut self, id: TerminalId, held: HeldAgent) {
        self.startup_custody.hold_agent(id, held);
        // Its console leaves the list until it reconnects.
        self.inventory_changed();
        // Windows are told of it with what other chats left unfinished.
        self.watchers_state.notifications_changed();
        self.held_by_itself();
    }

    /// The retained conversation `id` was adopted again or proved closed, so
    /// nothing is left to hold for it or to explain.
    pub(super) fn settle_native_adoption(&mut self, id: TerminalId) {
        self.native_adoption_failures.clear(id);
        if self.startup_custody.release_agent(id) {
            self.inventory_changed();
            crate::daemon::wake();
            // One closed without being adopted again never joins `chats`, whose
            // removal would forget what it was doing.
            if !self.chats.contains_key(&id)
                && let Some(unfinished) = self.services.unfinished()
            {
                let _ = unfinished.removed(id);
            }
            self.watchers_state.notifications_changed();
            // What was sent to it meanwhile is still queued.
            if let Some(courier) = self.services.mailbox() {
                courier.wake();
            }
        }
    }

    fn held_by_itself(&mut self) {
        if self.startup_state() == StartupState::Ready {
            self.recheck_history_readers();
        }
        crate::daemon::wake();
        self.keep_running_for_recovery();
    }

    /// The update checkpoint this daemon's restore accepted, which names every
    /// original its recovery may still hold.
    pub(super) fn retained_startup_checkpoint(
        &self,
    ) -> Option<&crate::upgrade::handoff::Checkpoint> {
        self.retained_startup_checkpoint.as_ref()
    }

    pub(in crate::host) fn pause_update_terminals(&mut self, ids: &[TerminalId]) {
        // A held agent still runs, and Retry starts it another console.
        let paused: Vec<_> = ids
            .iter()
            .copied()
            .filter(|&id| self.held_agent(id).is_none())
            .collect();
        self.paused_update_terminals.extend(paused);
    }

    /// A retained failure outranks custody still awaiting its outcome: it is
    /// never cleared, so waiting on the remaining custody cannot finish startup.
    pub(super) fn startup_state(&self) -> StartupState {
        self.lifecycle.startup_state()
    }

    pub(super) fn startup_state_before_publication(&self) -> StartupState {
        self.lifecycle.startup_state_before_publication()
    }

    /// A snapshot for background admission. The development fixture reads
    /// its marker separately, outside the control gate and host lock.
    pub(super) fn startup_ready_from_state(&self) -> bool {
        self.lifecycle.startup_ready_from_state()
    }

    fn settle_startup_custody(&mut self, id: &TerminalId) {
        if self.startup_custody.remove(id) {
            if self.startup_state() == StartupState::Ready {
                self.recheck_history_readers();
            }
            crate::daemon::wake();
        }
    }

    #[cfg(test)]
    pub(in crate::host) fn retain_startup_checkpoint_for_test(
        &mut self,
        checkpoint: crate::upgrade::handoff::Checkpoint,
    ) {
        self.retained_startup_checkpoint = Some(checkpoint);
    }

    #[cfg(test)]
    pub(in crate::host) fn await_startup_for_test(&mut self, id: TerminalId) {
        self.startup_custody.insert(id);
    }

    pub(super) fn retain_startup_recovery(&mut self, message: String) {
        if self.startup_recovery.is_none() {
            self.lifecycle.set_startup_recovery(message.clone());
            self.startup_recovery = Some(message);
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if self.publishing_startup() {
                crate::daemon::wake();
            }
        }
        self.keep_running_for_recovery();
    }

    fn keep_running_for_recovery(&mut self) {
        // A late startup result cannot revoke already-owned ordinary exit.
        if !self.ordinary_exit_admitted() {
            if self.shutting_down()
                && let Some(courier) = self.services.mailbox()
            {
                courier.wake();
            }
            self.lifecycle.clear_shutdown_and_request();
        }
    }

    pub(super) fn startup_closed(&mut self, id: TerminalId, handle: &TerminalHandle) {
        if handle.is_completed()
            && self
                .terminals
                .get(&id)
                .is_some_and(|record| record.handle.same_worker(handle))
        {
            self.settle_startup_custody(&id);
            if self
                .publication_pending
                .get(&id)
                .is_some_and(|p| p.handle.same_worker(handle))
            {
                self.publication_pending.remove(&id);
            }
            if self.ordinary_exit_cleanup_pending() {
                // An adopted holder may have no local reaper credit. Exact
                // checked Close must wake the exit caller even if its client
                // remains connected and no reaper epoch changes.
                crate::daemon::wake();
            }
        }
    }

    /// Whether an original recovery holds still runs. Work started during
    /// the hold is independent of it and stops as on any shutdown.
    pub(super) fn recovery_owns_work(&self) -> bool {
        let held = |id: &TerminalId| !self.recovery_independence.contains(*id);
        let live = |id: &TerminalId| {
            self.terminals
                .get(id)
                .is_some_and(|record| !record.handle.is_completed())
        };
        if self.startup_custody.held.keys().any(live) {
            return true;
        }
        self.startup_recovery().is_some()
            && (self
                .terminals
                .iter()
                .any(|(id, record)| held(id) && !record.handle.is_completed())
                || self
                    .chats
                    .iter()
                    .any(|(id, record)| held(id) && record.handle().owns_work()))
    }

    pub(super) fn startup_blocks_shutdown(&self) -> bool {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self.publishing_startup() {
            return true;
        }
        !self.startup_custody.is_empty() || self.recovery_owns_work()
    }

    /// Somebody asked for the stop that follows, so the daemon doesn't come
    /// back by itself, whatever ends it from now on.
    pub(crate) fn stay_away(&self) {
        if !self.startup_blocks_shutdown() {
            crate::daemon::supervision::SERVICE.leave();
        }
    }

    pub(crate) fn request_shutdown(&mut self) {
        if self.startup_blocks_shutdown() {
            // A signal or ordinary stop is not actor-specific permission to
            // discard a committed replay prefix. Keep the recovery listener.
            return;
        }
        self.begin_shutdown();
        self.lifecycle.set_shutdown_requested(true);
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.lifecycle.shutdown_requested()
    }

    pub(crate) fn graceful_shutdown(&mut self) -> (Vec<TerminalHandle>, Vec<Arc<DeliveryQueue>>) {
        if self.startup_blocks_shutdown() {
            return (Vec::new(), Vec::new());
        }
        self.begin_shutdown();
        let handles = self
            .terminals
            .values()
            .map(|record| record.handle.clone())
            .collect();
        let deliveries = self.clients.values().cloned().collect();
        self.presentation.clear_subscriptions();
        (handles, deliveries)
    }
}

/// What [`HostState::validate_upgrade_capability`] answers once the inventory
/// moved since the capability was minted.
const INVENTORY_CHANGED: &str = "Daemon inventory changed; obtain a new upgrade preflight";

fn unix_time_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

fn not_found(terminal_id: TerminalId) -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::TerminalNotFound,
        format!("terminal {terminal_id} was not found"),
        false,
    )
}

#[cfg(test)]
mod bounded_input_upgrade_tests;
#[cfg(test)]
mod native_upgrade_tests;
#[cfg(test)]
mod redraw_identity_tests;
#[cfg(test)]
mod redraw_ordering_tests;
#[cfg(test)]
mod relaunch_lineage_tests;
// Linux only: its fixture pins each child by pidfd and reads its state and
// working directory from `/proc`.
#[cfg(all(test, target_os = "linux"))]
mod retained_child_shutdown_tests;
#[cfg(test)]
mod strict_upgrade_tests;

#[cfg(test)]
pub(super) mod tests;
