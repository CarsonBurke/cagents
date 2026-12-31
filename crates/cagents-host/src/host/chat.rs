use super::{
    control_gate::{self, ControlGate, Shared},
    lock::HostGuard,
    state::{ClientId, HostLock, HostState, SharedHost},
};
#[cfg(test)]
mod account_isolation_tests;
#[cfg(test)]
mod account_move_tests;
#[cfg(test)]
mod account_recovery_target_tests;
pub(super) mod background_close;
pub(super) mod capacity;
pub(super) use capacity::open_saved_history;
mod codex_owners;
mod end_codex;
pub(super) use end_codex::end_codex;
mod commands;
mod publish;
mod terminal_origin;
pub(super) mod trust;
pub(in crate::host) use publish::recorded_agent_for_resume;
use publish::*;
pub(super) use publish::{LaunchFence, StartExecutionError};
pub(in crate::host) use trust::{mode_within_limits, settle_payers};
mod account_recovery;
#[cfg(all(test, target_os = "linux"))]
pub(in crate::host) use account_recovery::BEFORE_RETAINED_UPGRADE_CONFIRMATION;
use account_recovery::*;
#[cfg(test)]
pub(in crate::host) use account_recovery::{
    AFTER_CARRIED_QUEUE_ARCHIVED, BEFORE_CARRIED_QUEUE_READ, REACHED, Reached,
};
pub(in crate::host) use account_recovery::{
    AutomaticSwitch, CarriedLimitQueue, DirectResume, can_resume_parked_direct,
    can_resume_stopped_login, may_be_named, recover_account, reopened_unnamed_login, resume_direct,
};
mod lost_execution;
use lost_execution::*;
pub(in crate::host) use lost_execution::{
    SCHEDULED_AGENT, fence_lost_automation, fence_lost_automation_launch, let_go_of_lost,
    lost_processes, nothing_runs,
};
mod upgrade;
use commands::*;
pub(in crate::host) use commands::{Begun, Unanswered, prepare_ordinary_pane_resume};
pub(super) use commands::{answer_pending, find};
#[cfg(target_os = "macos")]
pub(super) use upgrade::record_agent_login_path;
#[cfg(target_os = "linux")]
pub(super) use upgrade::record_agent_search_path;
use upgrade::*;
pub(super) use upgrade::{
    close_terminal_actor, owns_codex_listener, paired_upgrade_recipe, preflight_for_terminal_close,
    replays, resolve_upgrade, restore_upgrade, restore_upgrade_with_queue_budget,
    restored_terminal_source, stop_failed_upgrade_restore, validate_upgrade_environment,
};
pub(super) mod codex_reconnect;
mod console_relaunch;
mod crashed;
mod stopped_login;
pub(super) use console_relaunch::{
    checkpoint as console_checkpoint, end_unpaired as end_unpaired_console, matched_cli,
    require_ended as require_console_ended,
};
pub(in crate::host) use crashed::{CrashResume, crash_resume, resumes_after_stop};
#[cfg(test)]
pub(super) mod console_relaunch_tests;
#[cfg(test)]
mod failed_upgrade_stop_tests;
pub(super) mod floor_history;
#[cfg(test)]
mod hidden_observation_tests;
pub(super) mod history_retirement;
#[cfg(test)]
mod lost_agent_close_tests;
#[cfg(test)]
mod lost_codex_owner_close_tests;
mod native_cleanup;
mod native_recovery;
pub(super) use native_recovery::restore_ready_checkpoint;
mod owned_listener;
pub(super) use owned_listener::{
    Roots as CodexListenerRoots, SharedRoots as SharedCodexListenerRoots,
    keep_legacy_listeners_fresh as keep_legacy_codex_listeners_fresh,
};
pub(super) mod inventory;
mod paired_close;
pub(in crate::host) mod pane_start;
pub(in crate::host) mod presentation;
pub(in crate::host) use presentation::StartMode;
pub(super) mod queue_transfer;
mod resumed_panes;
pub(in crate::host) use resumed_panes::adopt_resumed_panes;
use resumed_panes::adopt_resumed_plain_chat_pane;
#[cfg(test)]
mod resumed_pane_recovery_tests;
pub(super) mod retained_actor;
#[cfg(test)]
pub(super) mod retained_actor_tests;
#[cfg(test)]
mod retained_admission_tests;
#[cfg(test)]
mod retained_converted_cleanup_tests;
#[cfg(test)]
mod retained_execution_exit_tests;
#[cfg(test)]
mod retained_identity_tests;
#[cfg(test)]
mod retained_pending_cleanup_tests;
#[cfg(test)]
mod retained_pending_installation_tests;
#[cfg(test)]
mod retained_publication_tests;
#[cfg(test)]
mod retained_receipt_collection_tests;
#[cfg(test)]
pub(super) mod retained_resolution_tests;
mod retained_resume;
pub(super) use retained_resume::provider_ended;
pub(super) mod settings_watch;
#[cfg(test)]
mod start_retryability_tests;
#[cfg(test)]
mod startup_tests;
pub(in crate::host) mod transcript_flush;
#[cfg(test)]
mod transcript_retention_tests;
#[cfg(test)]
mod unfinished_tests;
mod unrecorded;
#[cfg(test)]
mod unserved_resume_tests;
pub(super) mod upgrade_resolution;
use super::delivery::Outbound;
use crate::{
    agent::Provider,
    agent_execution::{HostedSession, Origin},
    chat::{
        self, Session,
        runtime::{Handle, Update, UpgradeRestoreQueueBudget},
    },
    model::{CardId, HostSessionProof, TerminalId},
    terminal_ipc::{
        ClientRequest, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode, ServerEnvelope,
        ServerMessage, ServerResponse, validate_proof,
    },
};
pub(super) use native_cleanup::{NativeClose, close_retained as close_retained_native};
#[cfg(target_os = "linux")]
pub(in crate::host) use native_recovery::reconcile_reopened_authority;
pub(super) use native_recovery::restore_orphaned_native;
pub(super) use native_recovery::restore_orphaned_native_preserving;
pub(super) use native_recovery::{AdoptionFailures, reattach_left, reconnect_held_agent};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, Weak},
    thread,
    time::{Duration, Instant},
};

pub(super) struct Record {
    pub(super) console_recipe: Option<crate::model::LaunchRecipe>,
    pub(super) paired_terminal: Option<crate::terminal::TerminalHandle>,
    // Retain the exact CLI/account that authorized a shared Codex attachment.
    pub(super) source_process: Option<crate::model::agent_recovery::AgentProcess>,
    pub(super) stream: Arc<crate::host::lock::LeafMutex<presentation::ChatStream>>,
    pub completion_observed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Availability {
    Running,
    Retiring,
    Parked,
    Exited,
}

impl Availability {
    pub(super) fn of(handle: &Handle, retiring: bool) -> Self {
        if retiring {
            return Self::Retiring;
        }
        use chat::runtime::ProviderState;
        match handle.provider_state() {
            ProviderState::Running => Self::Running,
            ProviderState::Retiring => Self::Retiring,
            ProviderState::Parked => Self::Parked,
            ProviderState::Exited => Self::Exited,
        }
    }
}

/// Whether the agent of `handle` ended and a message can start it again in the
/// conversation its provider confirmed.
pub(super) fn resumes_ended(handle: &Handle) -> bool {
    handle.is_completed()
        && !handle.is_read_only_history()
        && !handle.is_close_only()
        && !handle.lost_helper()
        && handle.confirmed_session_id().is_some()
}

/// Whether `handle` is a helper that kept a chat after its agent ended. It
/// answers for the chat's final state, and no longer for a live attachment.
pub(super) fn keeps_ended(handle: &Handle) -> bool {
    handle.actor_identity().is_some()
        && handle.is_completed()
        && !handle.is_close_only()
        && !handle.lost_helper()
}

/// Snapshot the identities of running actors, paging readers and pending transitions.
pub(super) fn hosted_transcript_sessions(
    host: &SharedHost,
) -> Option<(
    chat::protocol::HostedTranscriptSessions,
    HostGuard<'_, HostState>,
)> {
    // Eviction rechecks under the session's storage lock. Defer if host work
    // already owns the roster, since it could be waiting on that session.
    let state = host.try_lock()?;
    if state.shutting_down()
        || state.startup_state() != crate::terminal_ipc::StartupState::Ready
        || state.transcript_handoffs != 0
    {
        return None;
    }
    let mut roster = chat::protocol::HostedTranscriptSessions::default();
    for record in state.chats.values() {
        let launch = &record.session().launch;
        if matches!(
            launch.provider,
            Provider::Claude | Provider::Antigravity | Provider::Codex
        ) {
            // A history page can own the actor snapshot while we own the host
            // roster. Defer collection so ordinary host requests can proceed.
            let current = record.handle().try_session_id()?;
            if launch.provider == Provider::Antigravity {
                roster.include_antigravity(
                    launch.session_id.as_deref(),
                    current.as_deref(),
                    record.handle().antigravity_transcript_home(),
                );
            } else {
                roster.include(launch.provider, launch.session_id.as_deref());
                if current != launch.session_id {
                    roster.include(launch.provider, current.as_deref());
                }
            }
        }
    }
    for launch in state
        .chat_spawning
        .all()
        .map(|session| &session.launch)
        .chain(
            state
                .native_actor_startups
                .values()
                .flat_map(|startup| [&startup.source.launch, &startup.requested.launch]),
        )
        .chain(
            state
                .native_closing
                .values()
                .flat_map(|close| [&close.source().launch, &close.named().launch]),
        )
    {
        roster.include(launch.provider, launch.session_id.as_deref());
    }
    Some((roster, state))
}

impl Record {
    /// Whether this attachment still runs a provider. A history reader stays
    /// resident to page saved text without running one.
    pub(super) fn provider_running(&self) -> bool {
        self.handle().provider_running()
    }

    pub(super) fn unsubscribed_history(&self) -> bool {
        self.stream().unsubscribed_history()
    }

    fn subscribe(&mut self, client: ClientId) -> (Session, Handle, uuid::Uuid) {
        let mut stream = self.stream();
        stream.subscribe(client);
        (
            stream.session.clone(),
            stream.handle.clone(),
            stream.execution_instance,
        )
    }

    /// Keeps the clients of `previous` attached to this record, which is about
    /// to take its place under the same ID and the same host lock: a window
    /// that asked for nothing goes on showing the conversation. Their notices
    /// start after `after_generation` of this record's actor.
    fn carry_subscribers(&self, previous: &Self, after_generation: u64) {
        // One stream at a time: both have the same lock rank.
        let (subscribers, observations) = {
            let previous = previous.stream();
            (previous.subscribers.clone(), previous.observations.clone())
        };
        let mut stream = self.stream();
        for (client, visible) in subscribers {
            stream.subscribers.insert(client, visible);
            stream.observations.insert(
                client,
                Observation {
                    epoch: observations.get(&client).map_or(0, |known| known.epoch),
                    after_generation,
                    notified: false,
                },
            );
        }
        stream.handle.set_visible(stream.any_visible());
    }

    /// Only the last visible subscriber leaving changes the actor's visibility.
    pub(super) fn detach(&mut self, client: ClientId) -> bool {
        self.stream().detach(client)
    }

    pub(in crate::host) fn returning_terminal(&self) -> bool {
        self.stream().returning_terminal
    }

    pub(in crate::host) fn set_returning_terminal(&mut self, value: bool) {
        let mut stream = self.stream();
        stream.returning_terminal = value;
        stream.returning_to = None;
    }

    pub(in crate::host) fn start_mode(&self) -> StartMode {
        self.stream().start_mode.clone()
    }

    pub(in crate::host) fn set_start_mode(&self, start: StartMode) {
        self.stream().start_mode = start;
    }

    /// See [`presentation::ChatStream::starts_unnoted`].
    pub(in crate::host) fn starts_unnoted(&self) -> bool {
        self.stream().starts_unnoted
    }

    pub(in crate::host) fn set_starts_unnoted(&self, unnoted: bool) {
        self.stream().starts_unnoted = unnoted;
    }

    /// The terminal this stopped chat still waits for, where that one started
    /// and couldn't take the chat's place.
    pub(in crate::host) fn returning_to(&self) -> Option<TerminalId> {
        self.stream().returning_to
    }

    pub(in crate::host) fn wait_for_terminal(&mut self, terminal: TerminalId) {
        self.stream().returning_to = Some(terminal);
    }

    /// The conversation as its actor now holds it: the source it started
    /// from, with the provider conversation ID and continuity the actor has
    /// learned since. A new conversation learns its ID only after it starts,
    /// so `session` alone may name none.
    pub(in crate::host) fn current_session(&self) -> Session {
        self.stream().current_session()
    }

    /// `source` as its provider has named it since: this conversation's
    /// current session when `source` is the one it started from. Any other
    /// source, such as an alias an upgrade left, names an older identity
    /// and keeps its own.
    pub(in crate::host) fn names(&self, source: &Session) -> Session {
        let stream = self.stream();
        if stream.session == *source {
            stream.current_session()
        } else {
            source.clone()
        }
    }

    /// The private recipe is installed only by the execution service after
    /// accepting this actor. A CLI basename or user-supplied argv is no proof.
    pub(super) fn owns_execution_console(&self) -> bool {
        let stream = self.stream();
        stream
            .session
            .terminal
            .as_ref()
            .is_some_and(|terminal| self.accepts_console_for(stream.session.id, terminal))
    }

    pub(super) fn accepts_execution_console(
        &self,
        terminal: &crate::model::TerminalSession,
    ) -> bool {
        let session_id = self.stream().session.id;
        self.accepts_console_for(session_id, terminal)
    }

    fn accepts_console_for(
        &self,
        session_id: TerminalId,
        terminal: &crate::model::TerminalSession,
    ) -> bool {
        terminal.id == session_id
            && terminal.owned_codex_listener.is_none()
            && self.console_recipe.as_ref() == Some(&terminal.launch)
    }
}

/// Terminal records keep their launch continuity; published descriptors project
/// Live/Detached for each subscriber. Compare the full remaining descriptor and
/// any published daemon proof. Resume hints are observed metadata that can be
/// enriched while the same worker runs; callers must match the private worker.
pub(super) fn matches_paired_terminal(
    actual: &crate::model::TerminalSession,
    source: &crate::model::TerminalSession,
    proof: &HostSessionProof,
) -> bool {
    if source
        .continuity
        .live_proof()
        .as_ref()
        .is_some_and(|source| source != proof)
    {
        return false;
    }
    let mut actual = actual.clone();
    actual.continuity = source.continuity.clone();
    actual.resume_hint = source.resume_hint.clone();
    actual == *source
}

// Transition evidence is not an actor: no transcript, socket, store or execution
// environment survives a successful replacement. Keep it until the GUI confirms
// durable ownership of the terminal, never merely until a response or attach.
pub(super) struct TerminalHandoff {
    pane: Option<CardId>,
    source: Session,
    terminal: crate::model::TerminalSession,
    generation: u64,
    subscribers: BTreeMap<ClientId, bool>,
    /// After this moment no window can still be waiting to save this
    /// replacement, counted from the conversion or from the most recent replay
    /// of its response, whichever happened last.
    acknowledgement_deadline: Instant,
}

/// A window acknowledges a receipt one round trip after its own durable save,
/// and it retries on every refresh and every start, so a receipt still
/// outstanding long afterwards belongs to a window that will never save it: it
/// crashed, it discarded the card, or its own store is permanently unwritable.
/// Without this bound the daemon could never checkpoint again, which leaves
/// terminating every hosted session as the only way to install a new build.
pub(super) const ACKNOWLEDGEMENT_GRACE: Duration = Duration::from_secs(300);

impl TerminalHandoff {
    /// The transcripts the conversation and its replacement terminal carry.
    pub(super) fn transcript_paths(&self) -> impl Iterator<Item = &std::path::PathBuf> {
        self.source
            .terminal
            .as_ref()
            .and_then(|terminal| terminal.transcript_path.as_ref())
            .into_iter()
            .chain(self.terminal.transcript_path.as_ref())
    }

    /// Where both sides of the handoff run.
    pub(super) fn working_directories(&self) -> [&std::path::Path; 2] {
        [
            &self.source.launch.recipe.working_directory,
            &self.terminal.launch.working_directory,
        ]
    }

    pub(super) fn new(
        source: Session,
        terminal: crate::model::TerminalSession,
        generation: u64,
        subscribers: BTreeMap<ClientId, bool>,
        acknowledgement_deadline: Instant,
    ) -> Self {
        Self {
            pane: None,
            source,
            terminal,
            generation,
            subscribers,
            acknowledgement_deadline,
        }
    }

    /// Whether no window can still be waiting to save this replacement.
    ///
    /// Attachment is deliberately not the question: a window drops its chat
    /// connection as part of the conversion and acknowledges over a fresh one,
    /// so every receipt is unattached from the moment it exists.
    pub(super) fn unacknowledgeable(&self, now: Instant) -> bool {
        now >= self.acknowledgement_deadline
    }

    /// A window that just received the replacement's identity again owes its
    /// durable save from that moment, not from the original conversion.
    pub(super) fn reissue(&mut self, now: Instant) {
        self.acknowledgement_deadline = now + ACKNOWLEDGEMENT_GRACE;
    }

    pub(super) fn replacement(&self) -> &crate::model::TerminalSession {
        &self.terminal
    }

    fn terminal_origin(&self) -> Option<(CardId, TerminalId)> {
        let pane = self.pane?;
        let source = self.source.terminal.as_ref()?;
        (source.id == self.source.id
            && source.id != self.terminal.id
            && source.transcript_path == self.terminal.transcript_path
            && self
                .source
                .launch
                .resumes_in_terminal(&self.terminal.launch))
        .then_some((pane, source.id))
    }

    fn snapshot(&self) -> chat::Snapshot {
        chat::Snapshot {
            generation: self.generation,
            session_id: self.source.launch.session_id.clone(),
            exited: true,
            detail: "Returned to terminal; complete the retained terminal handoff".into(),
            ..Default::default()
        }
    }

    fn validate_source(&self, source: &Session) -> Result<(), ProtocolError> {
        if self.source.launch.provider != source.launch.provider
            || self.source.launch.recipe != source.launch.recipe
            || (source.launch.session_id.is_some()
                && source.launch.session_id != self.source.launch.session_id)
        {
            return Err(error(
                "Native chat recovery identity does not match the terminal handoff",
            ));
        }
        Ok(())
    }

    fn require_attached(&self, client: ClientId) -> Result<(), ProtocolError> {
        if !self.subscribers.contains_key(&client) {
            return Err(ProtocolError::new(
                ProtocolErrorCode::PermissionDenied,
                "Client is not attached to this chat",
                false,
            ));
        }
        Ok(())
    }

    pub(super) fn detach(&mut self, client: ClientId) {
        self.subscribers.remove(&client);
    }
}

pub(super) struct PendingBinding {
    preview: chat::BindingPreview,
    process: crate::model::agent_recovery::AgentProcess,
    expires: Instant,
}

impl PendingBinding {
    pub(super) fn working_directory(&self) -> &std::path::Path {
        &self.process.launch.working_directory
    }

    pub(super) fn is_live(&self, now: Instant) -> bool {
        self.expires > now
    }

    pub(super) fn matches_token(&self, token: &str) -> bool {
        self.preview.token == token
    }

    fn authorizes(
        &self,
        process: &crate::model::agent_recovery::AgentProcess,
        id: &str,
        now: Instant,
    ) -> bool {
        self.expires > now
            && self.process == *process
            && process.provider == Provider::Codex
            && self.preview.session_id == id
    }
}

fn preview(
    host: &SharedHost,
    session: Session,
    source: HostSessionProof,
) -> Result<ServerResponse, ProtocolError> {
    let id = session
        .launch
        .session_id
        .as_deref()
        .filter(|id| id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
        .ok_or_else(|| error("Enter the complete conversation UUID, not a name or prefix"))?;
    if session.launch.provider != Provider::Codex {
        return Err(error(
            "Explicit shared-server selection is only supported for Codex",
        ));
    }
    validate_proof(Some(&source), host.proof())?;
    let handle = host
        .presentation()
        .live_worker_handle(session.id)
        .ok_or_else(|| unavailable("The source terminal is no longer running"))?;
    let process = handle
        .observe_agent_process()
        .filter(|process| process.provider == Provider::Codex)
        .ok_or_else(|| unavailable("The source is no longer a foreground Codex CLI"))?;
    let (title, working_directory) =
        crate::agent::observe::codex_preview(&process.recovery, id).map_err(unavailable)?;
    // Cwd is displayed to the user, not used to infer a conversation binding.
    if handle.observe_agent_process().as_ref() != Some(&process) {
        return Err(error(
            "The foreground process changed during preview; retry",
        ));
    }
    let preview = chat::BindingPreview {
        token: uuid::Uuid::new_v4().to_string(),
        session_id: id.to_owned(),
        title,
        working_directory,
    };
    validate_proof(Some(&source), host.proof())?;
    let now = Instant::now();
    if !host.chat_bindings().insert_bounded(
        session.id,
        PendingBinding {
            preview: preview.clone(),
            process,
            expires: now + Duration::from_secs(120),
        },
        now,
        128,
    ) {
        return Err(unavailable(
            "Too many pending conversation selections; retry after they expire",
        ));
    }
    Ok(ServerResponse::ChatPreviewed { preview })
}

/// Enumerates the source account's open conversations without issuing a token
/// or recording a pending binding, because listing must grant no attach right.
fn candidates(
    host: &SharedHost,
    session: Session,
    source: HostSessionProof,
) -> Result<ServerResponse, ProtocolError> {
    if session.launch.provider != Provider::Codex {
        return Err(error(
            "Explicit shared-server selection is only supported for Codex",
        ));
    }
    validate_proof(Some(&source), host.proof())?;
    let handle = host
        .presentation()
        .live_worker_handle(session.id)
        .ok_or_else(|| unavailable("The source terminal is no longer running"))?;
    let process = handle
        .observe_agent_process()
        .filter(|process| process.provider == Provider::Codex)
        .ok_or_else(|| unavailable("The source is no longer a foreground Codex CLI"))?;
    let candidates =
        crate::agent::observe::codex_candidates(&process.recovery).map_err(unavailable)?;
    // The listing describes the account observed above, so a replaced foreground
    // process means it describes some other CLI and must not be presented.
    if handle.observe_agent_process().as_ref() != Some(&process) {
        return Err(error(
            "The foreground process changed while the conversations were being listed; retry",
        ));
    }
    Ok(ServerResponse::ChatCandidates { candidates })
}

#[derive(Clone, Default)]
pub(super) struct Observation {
    epoch: u64,
    after_generation: u64,
    notified: bool,
}

impl Observation {
    fn acknowledge(&mut self, epoch: u64, generation: u64) {
        if epoch > self.epoch {
            self.epoch = epoch;
            self.after_generation = generation;
            self.notified = false;
        }
    }

    fn accepts(&self, generation: u64) -> bool {
        !self.notified && generation > self.after_generation
    }
}
fn error(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
}
/// A read that failed while the conversation's owner was alive may succeed
/// when the reader tries again.
fn read_failure(failure: crate::chat::runtime::ReadFailure) -> ProtocolError {
    if failure.transient {
        retryable_unavailable(failure.message)
    } else {
        unavailable(failure.message)
    }
}
fn unavailable(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, false)
}
fn setup_error(failure: chat::protocol::SetupError) -> ProtocolError {
    match failure {
        chat::protocol::SetupError::Invalid(message) => error(message),
        chat::protocol::SetupError::Unavailable(message) => retryable_unavailable(message),
        chat::protocol::SetupError::Refused(error) => error,
    }
}
fn retryable_unavailable(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, true)
}

fn launch_account_error(failure: crate::account::registry::LaunchAccountError) -> ProtocolError {
    use crate::account::registry::LaunchAccountError;

    let message = failure.to_string();
    match failure {
        LaunchAccountError::Removed {
            provider,
            key,
            restorable_home,
            ..
        } => ProtocolError::new(
            ProtocolErrorCode::ManagedAccountRemoved(crate::terminal_ipc::RemovedAccount {
                provider,
                key,
                restorable_home,
            }),
            message,
            false,
        ),
        LaunchAccountError::Archived { .. } | LaunchAccountError::UnregisteredAntigravityHome => {
            ProtocolError::new(ProtocolErrorCode::AccountRemoved, message, false)
        }
        LaunchAccountError::Unreadable(error) => {
            let retryable = !matches!(
                error.kind(),
                std::io::ErrorKind::InvalidData | std::io::ErrorKind::Unsupported
            );
            ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, retryable)
        }
    }
}
fn check_launch_account(launch: &chat::Launch) -> Result<(), ProtocolError> {
    crate::account::registry::authorize_spawn(
        &launch.recipe.environment,
        Some(launch.provider),
        &launch.recipe.program,
        &launch.recipe.arguments,
    )
    .map(drop)
    .map_err(launch_account_error)
}

fn attached(state: &HostState, client: ClientId, id: TerminalId) -> Result<&Record, ProtocolError> {
    let record = state
        .chats
        .get(&id)
        .ok_or_else(|| unavailable(chat::failure::NOT_HOSTED))?;
    if record.handle().is_close_only() {
        return Err(unavailable(
            "This exact retained actor is reserved for cleanup",
        ));
    }
    if !record.has_subscriber(client) {
        return Err(ProtocolError::new(
            ProtocolErrorCode::PermissionDenied,
            "Client is not attached to this chat",
            false,
        ));
    }
    Ok(record)
}
fn attached_mut(
    state: &mut HostState,
    client: ClientId,
    id: TerminalId,
) -> Result<&mut Record, ProtocolError> {
    let record = state
        .chats
        .get_mut(&id)
        .ok_or_else(|| unavailable(chat::failure::NOT_HOSTED))?;
    if record.handle().is_close_only() {
        return Err(unavailable(
            "This exact retained actor is reserved for cleanup",
        ));
    }
    if !record.has_subscriber(client) {
        return Err(ProtocolError::new(
            ProtocolErrorCode::PermissionDenied,
            "Client is not attached to this chat",
            false,
        ));
    }
    Ok(record)
}
/// Helper callbacks enqueue durable work; they never refresh or close their
/// own proxy while its ordered publication fence is held.
pub(super) fn changed_owned(
    host: &Weak<HostLock>,
    id: TerminalId,
    instance: uuid::Uuid,
    update: Update,
) {
    let Some(owner) = host.upgrade() else {
        return;
    };
    match update {
        Update::RetainedOutcomes => retained_actor::wake(&owner, id),
        Update::Execution { run, update } => {
            super::agent_execution::observed(&owner, id, instance, run, update)
        }
        update => changed_for_instance(host, id, Some(instance), update),
    }
}

fn changed(host: &Weak<HostLock>, id: TerminalId, update: Update) {
    changed_for_instance(host, id, None, update);
}

#[cfg(test)]
thread_local! {
    // A one-shot witness before acquiring the attention ownership registry.
    static ATTENTION_REGISTRY_REACHED: std::cell::RefCell<Option<std::sync::mpsc::Sender<()>>> = const { std::cell::RefCell::new(None) };
}

fn registry_automation_owns_attention(
    registry: &super::model::Registry,
    id: TerminalId,
) -> Result<bool, String> {
    registry
        .agent_for_session(id)
        .and_then(|agent| match agent {
            Some(agent) => Ok(matches!(
                agent.origin,
                crate::agent_execution::Origin::Automation { .. }
            )),
            // An observation can arrive just after the saved run
            // moves to history. Its attention is still run-scoped.
            None => registry.archived_automation_session(id),
        })
}

/// Whether `id`'s attention belongs to an automation run (or ownership could
/// not be verified) rather than a session-scoped notification.
///
/// Always called outside `HostState` and `ChatStream`.
fn automation_owns_attention(host: &SharedHost, id: TerminalId) -> bool {
    let owned = match super::agent_execution::registry(host) {
        Ok(registry) => {
            #[cfg(test)]
            ATTENTION_REGISTRY_REACHED.with(|signal| {
                if let Some(signal) = signal.borrow_mut().take() {
                    let _ = signal.send(());
                }
            });
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            registry_automation_owns_attention(&registry, id)
        }
        Err(_) if super::workspace_reopening(host) => {
            #[cfg(target_os = "linux")]
            {
                super::model::Registry::read_reopening_workspace(|registry| {
                    registry_automation_owns_attention(registry, id)
                })
            }
            #[cfg(not(target_os = "linux"))]
            {
                Err("The agent execution registry is unavailable".into())
            }
        }
        Err(_) => return false,
    };
    match owned {
        Ok(true) => true,
        Err(error) => {
            tracing::warn!(%error, "cannot resolve native attention ownership");
            true
        }
        Ok(false) => false,
    }
}

fn changed_for_instance(
    host: &Weak<HostLock>,
    id: TerminalId,
    instance: Option<uuid::Uuid>,
    update: Update,
) {
    let Some(host) = host.upgrade() else {
        return;
    };
    // A prompt that appears or goes is announced by the session's attention
    // and activity, including an automation's, whose attention stops below.
    if matches!(
        &update,
        Update::Attention(_)
            | Update::AttentionContext { .. }
            | Update::Activity { .. }
            | Update::PromptAvailable
    ) {
        super::automations::prompts::wake(&host);
    }
    if matches!(
        &update,
        Update::Attention(_) | Update::AttentionContext { .. }
    ) && automation_owns_attention(&host, id)
    {
        // Scheduled outcomes belong to the accepted run, not its temporary
        // provider process. The scheduler publishes committed run evidence.
        // Read outside HostState; a failed ownership read cannot safely turn
        // that evidence into a second, session-scoped notification.
        return;
    }
    let predecessors = if matches!(update, Update::TurnStarted { .. }) {
        super::notifications::predecessor_sessions(&host, id).unwrap_or_else(|error| {
            tracing::debug!(%error, session = %id, "could not resolve attention lineage");
            Default::default()
        })
    } else {
        Default::default()
    };
    if !matches!(update, Update::Observed { .. }) {
        let Some(stream_arc) = host.chat_presentation().stream(id) else {
            return;
        };
        let mut stream = stream_arc.lock();
        // Validate the producer under the same leaf stream lock that publishes
        // its update. A retired callback must never target a replacement
        // sharing this pane ID.
        if instance.is_some_and(|instance| stream.execution_instance != instance) {
            return;
        }
        if matches!(update, Update::RecordChanged) {
            if let Some(work) = host.services().work() {
                work.input_changed(id);
            }
            return;
        }
        if matches!(update, Update::QueueEnded) {
            let original = stream.session.clone();
            let current = stream.current_session();
            let execution = stream.execution_instance;
            let handle = stream.handle.clone();
            drop(stream);
            save_ended_queue(&host, &original, current, execution, &handle);
            return;
        }
        if let Update::ForkMade(fork) = &update {
            drop(stream);
            super::agent_execution::continuation::fork_made(&host, fork);
            return;
        }
        if matches!(update, Update::LeftToDo) {
            let execution = stream.execution_instance;
            let handle = stream.handle.clone();
            drop(stream);
            super::agent_execution::continuation::left_to_do_changed(&host, id, execution, &handle);
            return;
        }
        if let Update::TurnStarted { generation } = &update {
            if let Some(flush) = host.services().transcript_flush()
                && flush.is_pending(id)
            {
                flush.launch_known(id, stream.current_session().launch);
            }
            super::unfinished::turn_started(&host, id, *generation);
            if let Some(notifications) = host.services().notifications() {
                notifications.session_started_turn(id, predecessors);
            }
            return;
        }
        if matches!(
            &update,
            Update::Activity { .. }
                | Update::PromptAvailable
                | Update::Latest(_)
                | Update::ConversationNameChanged
        ) && let Some(flush) = host.services().transcript_flush()
        {
            if transcript_flush::stops(&update, stream.handle.is_idle()) {
                flush.keep(id, Some(stream.current_session().launch));
            } else if flush.is_pending(id) {
                flush.launch_known(id, stream.current_session().launch);
            }
        }
        match &update {
            Update::Activity { state, .. } if !stream.handle.is_ending() => {
                super::unfinished::activity(&host, &stream.current_session(), *state);
            }
            Update::BackgroundCommands(commands) => {
                if !stream.handle.is_ending() {
                    super::unfinished::commands(&host, &stream.current_session(), commands);
                }
                return;
            }
            Update::Latest(latest) => {
                if let Some(record) = host.services().unfinished() {
                    record.latest(id, latest);
                }
                return;
            }
            _ => {}
        }
        // A usage limit is a failure, and one may come after the activity.
        if matches!(update, Update::Activity { .. } | Update::FailureChanged) {
            host.tally_updates().notify_one();
        }
        if matches!(update, Update::Activity { .. })
            && let Some(work) = host.services().work()
        {
            work.activity_changed(id);
        }
        #[cfg(target_os = "macos")]
        if matches!(&update, Update::Activity { state, .. } if state.at_rest())
            && stream
                .handle
                .actor_identity()
                .is_some_and(|identity| identity.record.predates_macos_watch_fix())
        {
            capacity::provider_retirement::wake();
        }
        if matches!(
            &update,
            Update::PromptAvailable | Update::Activity { .. } | Update::FailureChanged
        ) && let Some(courier) = host.services().mailbox()
        {
            courier.wake();
        }
        if matches!(&update, Update::PromptAvailable | Update::Activity { .. })
            && let Some(schedules) = host.services().schedules()
        {
            schedules.wake();
        }
        if matches!(
            &update,
            Update::Activity { state, .. }
                if state.at_rest() || *state == crate::agent::ActivityState::Working
        ) {
            stream.attention_observed = true;
            if let Some(notifications) = host.services().notifications()
                && stream.handle.actor_identity().is_none()
            {
                host.services()
                    .sandbox_approvals()
                    .settle_provider_waiting(&stream.session, &notifications);
            }
        }
        if let Update::Attention(evidence) | Update::AttentionContext { evidence, .. } = &update {
            stream.attention_observed = true;
            if evidence.kind == crate::notifications::Kind::Waiting
                && let Some(reconciled) = stream.reconciled_waiting_generation
                && evidence
                    .key
                    .rsplit_once(":waiting:")
                    .and_then(|(_, generation)| generation.parse::<u64>().ok())
                    .is_some_and(|generation| generation <= reconciled)
            {
                return;
            }
            if evidence.kind == crate::notifications::Kind::Failed {
                super::unfinished::failed(&host, &stream.current_session());
            }
            if let Some(notifications) = host.services().notifications() {
                let content = match &update {
                    Update::AttentionContext { content, .. } => content.clone(),
                    _ => None,
                };
                notifications.record(
                    crate::notifications::Event::session(
                        id,
                        stream.session.launch.provider,
                        stream.session.launch.recipe.working_directory.clone(),
                        evidence.clone(),
                    )
                    .with_content(content),
                );
            }
            if evidence.kind == crate::notifications::Kind::Waiting {
                host.services().sandbox_approvals().provider_waiting(id);
                host.watchers().mobile_sessions_changed();
            }
            return;
        }
        if matches!(
            update,
            Update::Activity { .. }
                | Update::ConversationNameChanged
                | Update::FailureChanged
                | Update::Ready
                // The agent's own turn is over, though a subagent may work on.
                | Update::PromptAvailable
        ) {
            host.watchers().mobile_sessions_changed();
        }
        if matches!(update, Update::ConversationNameChanged) {
            super::unfinished::named(&host, id, stream.handle.session_id());
            if let Some(work) = host.services().work() {
                work.conversation_identity_changed(id);
            }
            if let Some(titles) = host.services().channel_titles() {
                titles.offer(super::workspace::titles::Target::Chat(id));
            }
            return;
        }
        if matches!(update, Update::Presentation) && stream.unsubscribed_history() {
            host.recheck_history_readers();
        }
        let presentation = matches!(update, Update::Presentation);
        let message = match &update {
            Update::Activity {
                state,
                generation,
                background,
            } => {
                let (overlay_gen, has_pending) =
                    host.services().sandbox_approvals().activity_overlay(id);
                let (state, background) = if has_pending {
                    (crate::agent::ActivityState::Approval, None)
                } else {
                    (*state, background.clone())
                };
                Some(ServerMessage::ChatActivity {
                    chat_id: id,
                    state,
                    generation: generation.saturating_add(overlay_gen),
                    background,
                })
            }
            Update::Presentation => Some(ServerMessage::ChatChanged { chat_id: id }),
            Update::AccountUsage {
                report,
                observed_at,
            } => Some(ServerMessage::ChatAccountUsage {
                chat_id: id,
                report: report.clone(),
                observed_at: *observed_at,
            }),
            Update::AgentAddresses(addresses) => Some(ServerMessage::ChatAgentAddresses {
                chat_id: id,
                addresses: addresses.clone(),
            }),
            Update::ActiveModel { revision, model } => Some(ServerMessage::ChatActiveModel {
                chat_id: id,
                revision: *revision,
                model: model.clone(),
            }),
            Update::Schedule {
                generation,
                schedule,
            } => Some(ServerMessage::ChatSchedule {
                chat_id: id,
                generation: *generation,
                schedule: schedule.clone(),
            }),
            Update::SideAnswer(answer) => Some(ServerMessage::ChatSideAnswer {
                chat_id: id,
                answer: answer.clone(),
            }),
            _ => None,
        };
        if let Some(message) = message {
            host.chat_presentation()
                .broadcast_stream(&stream, presentation, message);
        }
        drop(stream);
        if let Update::Activity { generation, .. } = update
            && host.chat_presentation().has_unconfirmed_deliberate_closes()
        {
            let withdraw = {
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                let withdraw = if let Some(&(recorded_instance, recorded_gen)) =
                    state.unconfirmed_deliberate_closes.get(&id)
                    && state
                        .chats
                        .get(&id)
                        .is_some_and(|record| record.execution_instance() == recorded_instance)
                {
                    let listed = state
                        .chats
                        .get(&id)
                        .is_some_and(|record| lists_chat_record(&state, record));
                    if !listed {
                        state.unconfirmed_deliberate_closes.remove(&id);
                        false
                    } else if generation > recorded_gen {
                        state.unconfirmed_deliberate_closes.remove(&id);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                state
                    .chat_presentation
                    .set_has_unconfirmed_deliberate_closes(
                        !state.unconfirmed_deliberate_closes.is_empty(),
                    );
                withdraw
            };
            if withdraw {
                super::state::forget_deliberate_close(&host, id);
            }
        }
        return;
    }
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    // Validate the producer under the same lock that publishes its update.
    // A retired callback must never target a replacement sharing this pane ID.
    if instance.is_some_and(|instance| {
        state
            .chats
            .get(&id)
            .is_none_or(|record| record.execution_instance() != instance)
    }) {
        return;
    }
    // A live provider that starts working again or becomes idle has settled
    // its request. Unknown may mean a lost attachment, so require a
    // completed actor without retained work before clearing on exit.
    if let Some(record) = state.chats.get(&id)
        && let Some(notifications) = state.services.notifications()
        && record.handle().actor_identity().is_none()
        && record.handle().is_completed()
        && !record.handle().owns_work()
    {
        notifications.clear_session_waiting(id);
    }
    let proof = state.proof_handle();
    let shutting_down = state.shutting_down();
    let HostState {
        chats,
        clients,
        claude_settings,
        unconfirmed_deliberate_closes,
        ..
    } = &mut *state;
    let Some(record) = chats.get_mut(&id) else {
        return;
    };
    // This is a request to reevaluate lifecycle state, not a cleanup receipt.
    // Check the exact current producer under HostState; a failed/retained owner
    // must not masquerade as released work. Remote proxies publish Resident
    // metadata before this callback, so this reads no helper or transcript.
    let handle = record.handle();
    let completed = handle.is_completed();
    let provider_ended = completed && !handle.provider_running();
    if provider_ended {
        claude_settings.unwatch(id);
    }
    let mut ended_session = None;
    let mut lost_helper_check = None;
    if !shutting_down {
        if handle.provider_confirmed_stopped() {
            let mut stream = record.stream();
            if !stream.provider_end_noted {
                stream.provider_end_noted = true;
                ended_session = Some(stream.session.clone());
            }
        } else if matches!(update, Update::Observed { .. })
            && handle.lost_helper()
            && let Some(identity) = handle.actor_identity()
        {
            let stream = record.stream();
            if !stream.provider_end_noted {
                lost_helper_check = Some((
                    identity.record,
                    stream.session.clone(),
                    proof.as_ref().clone(),
                ));
            }
        }
    }
    let released = completed && !record.handle().owns_work();
    // A phone goes on showing a conversation that its next message resumes.
    let mobile_ended = released
        && !record.returning_terminal()
        && !handle.provider_parked()
        && !resumes_ended(&handle);
    let archive = host.exited_queue_archive();
    let queue_ended = (completed
        && !record.returning_terminal()
        && !record.handle().is_read_only_history()
        && !archive.returned(record.execution_instance())
        && !archive.is_held_for_move(record.execution_instance()))
    .then(|| record.current_session());
    if let Update::Observed { generation } = &update {
        let mut stream = record.stream();
        // This update uses each hidden subscriber's own observation epoch.
        let subscribers: Vec<(ClientId, bool)> = stream
            .subscribers
            .iter()
            .map(|(&client, &visible)| (client, visible))
            .collect();
        for (client, visible) in subscribers {
            let delivery = clients.get(&client);
            if let (Some(source), Some(delivery)) = (&queue_ended, delivery) {
                let _ = delivery.push(Outbound::broadcast(
                    &proof,
                    ServerMessage::ChatQueueEnded {
                        source: source.clone(),
                        execution: stream.execution_instance,
                        current: true,
                    },
                ));
            }
            if !visible {
                let observation = stream.observations.entry(client).or_default();
                if observation.accepts(*generation)
                    && let Some(delivery) = delivery
                    && delivery
                        .push(Outbound::broadcast(
                            &proof,
                            ServerMessage::ChatObserved {
                                chat_id: id,
                                epoch: observation.epoch,
                            },
                        ))
                        .is_ok()
                {
                    observation.notified = true;
                }
            }
        }
        // An old producer callback can consume the shared rearm after an ACK
        // but arrive here with a pre-ACK generation. Keep waiting subscribers
        // armed; only successful delivery in their own epoch coalesces future
        // output. The daemon's own subscription has no delivery to coalesce
        // into, and would otherwise rearm after every update of an agent's
        // conversation for as long as it works. A close whose outcome is
        // unknown waits for a newer generation the same way.
        let unsettled = unconfirmed_deliberate_closes.get(&id).is_some_and(
            |&(recorded_instance, recorded_gen)| {
                recorded_instance == stream.execution_instance && *generation <= recorded_gen
            },
        );
        let waiting = stream.subscribers.iter().any(|(client, visible)| {
            !visible
                && clients.contains_key(client)
                && stream
                    .observations
                    .get(client)
                    .is_none_or(|observation| !observation.notified)
        });
        if unsettled || waiting {
            stream.handle.observe_next_update();
        }
    }
    // Whatever closes a chat fences it first, so a provider that ends
    // without that ended by itself. One goes with the helper that ran it.
    if (provider_ended || handle.lost_helper())
        && let Some(unfinished) = state.services.unfinished()
        && unfinished.ended(
            id,
            state.chat_spawning.contains_key(&id) || state.native_closing.contains_key(&id),
            super::unfinished::AtExit::of(&handle),
        )
    {
        state.watchers_state.notifications_changed();
        state.watchers_state.mobile_sessions_changed();
    }
    // The completion flag is published after the final Activity event.
    // An overview read triggered only by Activity can still see the old row.
    if mobile_ended {
        state.mobile_chat_ended(id);
    } else if completed {
        state.mobile_sessions_changed();
    }
    let withdraw_deliberate_close = if let Some(&(recorded_instance, recorded_gen)) =
        state.unconfirmed_deliberate_closes.get(&id)
        && state
            .chats
            .get(&id)
            .is_some_and(|record| record.execution_instance() == recorded_instance)
    {
        let listed = state
            .chats
            .get(&id)
            .is_some_and(|record| lists_chat_record(&state, record));
        if !listed {
            state.unconfirmed_deliberate_closes.remove(&id);
            false
        } else if matches!(update, Update::Observed { generation } if generation > recorded_gen) {
            state.unconfirmed_deliberate_closes.remove(&id);
            true
        } else {
            false
        }
    } else {
        false
    };
    state
        .chat_presentation
        .set_has_unconfirmed_deliberate_closes(!state.unconfirmed_deliberate_closes.is_empty());
    drop(state);
    if let Some(source) = ended_session {
        super::agent_execution::note_provider_ended(&host, source);
    } else if let Some((owner, source, host_proof)) = lost_helper_check
        && Handle::inspect_abandoned_actor(&owner, &host_proof).unwrap_or(false)
    {
        super::agent_execution::note_provider_ended(&host, source);
    }
    if withdraw_deliberate_close {
        super::state::forget_deliberate_close(&host, id);
    }
    if completed || handle.lost_helper() {
        // A completed conversation leaves the live mailbox directory even
        // when its failed owner still holds work for recovery. One whose
        // helper died is the courier's to settle.
        super::agent_execution::mailbox::wake(&host);
    }
    if instance.is_some() && released {
        crate::daemon::wake();
    }
}
/// Hydration may contact a retained helper and must run outside HostState.
/// Used for not-yet-installed actors whose `chat_added(id)` will reset any
/// predecessor's sandbox overlay.
fn session_snapshot(session: &Session, handle: &Handle) -> Result<ServerResponse, String> {
    if handle.is_close_only() {
        return Err(
            "The retained owner is reserved for exact cleanup; ordinary attachment is refused"
                .into(),
        );
    }
    let snapshot = handle.snapshot(None).ok_or(
        "The exact provider could not publish its attachment snapshot; ownership was preserved",
    )?;
    let mut session = session.clone();
    session.launch.session_id = snapshot.session_id.clone();
    session.native_continuity = snapshot.native_continuity.clone();
    Ok(ServerResponse::ChatAttached { session, snapshot })
}

/// Snapshot of an already-installed chat, with any live sandbox approval
/// overlay applied.
fn installed_session_snapshot(
    approvals: &super::sandbox_approvals::SandboxApprovals,
    session: &Session,
    handle: &Handle,
) -> Result<ServerResponse, String> {
    let mut response = session_snapshot(session, handle)?;
    if let ServerResponse::ChatAttached { snapshot, .. } = &mut response {
        approvals.apply_to_snapshot(session.id, snapshot);
    }
    Ok(response)
}

/// What a new subscriber is told of how the provider addresses a chat's
/// subagents, when it knows any.
pub(super) fn agent_addresses(host: &SharedHost, chat_id: TerminalId) -> Option<ServerMessage> {
    let stream = host.chat_presentation().stream(chat_id)?;
    let handle = stream.lock().handle.clone();
    // Read outside HostState: a retained actor answers from its last
    // published metadata, a local one from its own lock.
    let addresses = handle.agent_addresses();
    (!addresses.is_empty()).then_some(ServerMessage::ChatAgentAddresses { chat_id, addresses })
}

pub(super) fn active_model(host: &SharedHost, chat_id: TerminalId) -> Option<ServerMessage> {
    let stream = host.chat_presentation().stream(chat_id)?;
    let handle = stream.lock().handle.clone();
    let (revision, model) = handle.active_model();
    Some(ServerMessage::ChatActiveModel {
        chat_id,
        revision,
        model,
    })
}

/// Account usage reports and pending side answers a retained helper already
/// published, replayed after `ChatAttached` so pre-attach adoption cannot lose
/// them before a subscriber connects.
pub(super) fn retained_attachment_reports(
    host: &SharedHost,
    chat_id: TerminalId,
) -> Vec<ServerMessage> {
    let Some(stream) = host.chat_presentation().stream(chat_id) else {
        return Vec::new();
    };
    let handle = stream.lock().handle.clone();
    let mut messages = Vec::new();
    for report in handle.retained_account_reports() {
        if let Update::AccountUsage {
            report,
            observed_at,
        } = report
        {
            messages.push(ServerMessage::ChatAccountUsage {
                chat_id,
                report,
                observed_at,
            });
        }
    }
    for answer in handle.retained_side_answers() {
        messages.push(ServerMessage::ChatSideAnswer { chat_id, answer });
    }
    messages
}

fn current_session_snapshot(
    host: &SharedHost,
    session: Session,
    handle: Handle,
    execution_instance: uuid::Uuid,
) -> Result<ServerResponse, ProtocolError> {
    // Whoever opens a finished run came for its result. A parked chat, which
    // goes on when it is resumed, stays where its reader left it.
    let finished_run = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state.chats.get(&session.id).is_some_and(|record| {
            record.handle().same_attachment(&handle) && state.automation_chat_stopped(record)
        })
    };
    if finished_run {
        handle.show_end();
    }
    let response =
        installed_session_snapshot(&host.services().sandbox_approvals(), &session, &handle)
            .map_err(retryable_unavailable)?;
    if host.shutting_down() {
        return Err(retryable_unavailable(
            "Native attachment changed while its exact snapshot was loading",
        ));
    }
    host.chat_presentation()
        .verify_snapshot_attachment(&session, &handle, execution_instance)?;
    Ok(response)
}

fn announce_exited_queues_after_attach(
    host: &SharedHost,
    client: ClientId,
    requested: &Session,
    attached: &Session,
    resident: uuid::Uuid,
) {
    if host.shutting_down() || attached.proof.as_ref() != Some(host.proof()) {
        return;
    }
    let Some((check_prior, announce_current)) = host
        .chat_presentation()
        .exited_queue_attach_check(client, requested, attached, resident)
    else {
        return;
    };
    let Some(delivery) = host.watchers().delivery(client) else {
        return;
    };
    let announce = |execution, current| {
        let _ = delivery.push(ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: None,
            proof: host.proof().clone(),
            message: ServerMessage::ChatQueueEnded {
                source: attached.clone(),
                execution,
                current,
            },
        });
    };
    let archive = host.exited_queue_archive();
    if check_prior && let Some(execution) = archive.prior_execution(requested, attached, resident) {
        announce(execution, false);
    }
    if announce_current && !archive.returned(resident) && !archive.is_held_for_move(resident) {
        announce(resident, true);
    }
}

/// [`announce_exited_queues_after_attach`] for the client whose start of a chat
/// was answered with `response`. Reopening a conversation starts it under a new
/// ID and never attaches, and an earlier process of it can have left messages
/// no window has taken.
fn announce_exited_queues_after_start(
    host: &SharedHost,
    client: ClientId,
    response: &ServerResponse,
) {
    let ServerResponse::ChatAttached { session, .. } = response else {
        return;
    };
    let Some(stream) = host.chat_presentation().stream(session.id) else {
        return;
    };
    let resident = stream.lock().execution_instance;
    announce_exited_queues_after_attach(host, client, session, session, resident);
}

/// Announces an archived exited-queue remainder to every live subscriber
/// attached to `session.id`, setting `current` according to whether the
/// stream's execution instance is `execution`.
pub(in crate::host) fn announce_archived_queue(
    host: &SharedHost,
    session: &Session,
    execution: uuid::Uuid,
) {
    if host.shutting_down() {
        return;
    }
    let Some(stream) = host.chat_presentation().stream(session.id) else {
        return;
    };
    let (source, current, subscribers) = {
        let guard = stream.lock();
        if guard.returning_terminal || guard.handle.is_read_only_history() {
            return;
        }
        (
            guard.current_session(),
            guard.execution_instance == execution,
            guard.subscribers.keys().copied().collect::<Vec<_>>(),
        )
    };
    let proof = host.proof().clone();
    let watchers = host.watchers();
    for client in subscribers {
        if let Some(delivery) = watchers.delivery(client) {
            let _ = delivery.push(ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: None,
                proof: proof.clone(),
                message: ServerMessage::ChatQueueEnded {
                    source: source.clone(),
                    execution,
                    current,
                },
            });
        }
    }
}

fn same_conversation(a: &chat::Launch, b: &chat::Launch) -> bool {
    a.provider == b.provider && a.session_id.is_some() && a.session_id == b.session_id
}

fn resolve_source(
    handle: &crate::terminal::TerminalHandle,
    provider: Provider,
    selected: Option<&str>,
    selection_authorized: bool,
    explicit_environment: &BTreeMap<String, String>,
    transient_environment: Option<&BTreeMap<String, String>>,
) -> Result<
    (
        crate::model::agent_recovery::AgentProcess,
        crate::model::LaunchRecipe,
        String,
        Option<String>,
        Option<std::path::PathBuf>,
        Option<BTreeMap<String, String>>,
    ),
    ProtocolError,
> {
    use crate::model::agent_recovery::{bind_session, recipe_from_hint};
    if !provider.has_native_chat() {
        return Err(unavailable(provider.native_chat_refusal()));
    }
    let observation = handle
        .observe_conversation()
        .map_err(retryable_unavailable)?;
    let process = observation.agent.ok_or_else(|| {
        retryable_unavailable(
            "No supported foreground agent is running in this terminal. Focus its CLI and retry.",
        )
    })?;
    if process.provider != provider {
        return Err(error(
            "The foreground provider changed; retry from the current terminal",
        ));
    }
    let hint = observation.hint;
    let reported = observation.reported_session;
    let fresh = crate::model::agent_recovery::fresh_omp_session(&process);
    if fresh.is_some()
        && !handle.agent_activity().is_some_and(|activity| {
            activity.provider == provider && activity.state == crate::agent::ActivityState::Idle
        })
    {
        return Err(retryable_unavailable(
            "Wait for the fresh agent to be idle before switching; an unsaved in-flight exchange will not be discarded.",
        ));
    }
    let observed_id = if let Some(report) = &reported {
        report.saved.then(|| report.id.clone())
    } else {
        crate::agent::observe::exact_session(&process)
            .map_err(retryable_unavailable)?
            .or_else(|| {
                // A shared-server TUI can switch threads without changing argv
                // or PID. Codex requires confirmed shared-thread selection.
                if provider == Provider::Codex {
                    return None;
                }
                let recipe = hint.as_deref().and_then(recipe_from_hint)?;
                provider.resume_id(&recipe.arguments).map(str::to_owned)
            })
    };
    if observed_id
        .as_deref()
        .zip(selected)
        .is_some_and(|(actual, selected)| actual != selected)
    {
        return Err(error(
            "The active conversation changed before handoff; select the current conversation again",
        ));
    }
    // Codex's public shared server confirms the selected thread on attachment.
    // This is explicit selection, not a claim that cwd binds this TUI to a thread;
    // the source TUI stays alive and no second provider writer is spawned.
    let id = observed_id.or_else(|| {
        fresh.as_deref().and_then(|path| provider.session_file_id(path))
    }).or_else(|| {
        (provider == Provider::Codex && selection_authorized).then(|| selected.map(str::to_owned)).flatten()
    }).ok_or_else(|| {
        let message = match provider {
        // Only a CLI view of a thread this daemon serves can switch, and the
        // window doesn't offer it otherwise; this answers one that asks anyway.
        Provider::Codex => "Chat can't take over Codex while it runs in this terminal. To continue in chat, quit Codex and open the conversation from Resume conversation.",
        Provider::Claude => "Claude has not published an exact live conversation yet. Retry once its live session is available; the terminal has not been stopped.",
        Provider::Omp => "OMP has not published an exact live conversation or fresh-session boundary for this terminal. The terminal has not been stopped; no recent history will be selected.",
        // ACP agents leave only their command line to go by there, and that
        // may name a conversation since left.
        provider if provider.is_acp() && cfg!(target_os = "macos") => "On a Mac, cagents can't tell which conversation this agent is in, so its terminal can't switch to chat.",
        // Antigravity holds its conversation from the first message on.
        Provider::Antigravity => "Antigravity hasn't started a conversation in this terminal yet. Send it a message, then switch.",
        // Other ACP agents publish no live conversation of their own.
        _ => "This terminal does not name its conversation, so it cannot switch to chat. Resume a conversation by its ID in the terminal, then retry.",
        };
        let settled = provider == Provider::Codex || (cfg!(target_os = "macos") && provider.is_acp());
        if settled { unavailable(message) } else { retryable_unavailable(message) }
    })?;
    let mut recipe = bind_session(&process.recovery, &id).ok_or_else(|| error(
        "The active launch contains options that cannot be safely preserved. Resume the exact conversation with supported account and permission options, then retry.",
    ))?;
    if let Some(path) = &fresh {
        // bind_session validates and preserves account/runtime/permission options.
        // A provider-marked empty boundary has no resumable UUID yet. Explicit
        // session-dir makes OMP create a new session instead of auto-resuming one.
        recipe.arguments.truncate(recipe.arguments.len() - 2);
        recipe.arguments.extend([
            "--session-dir".into(),
            path.parent()
                .and_then(|parent| parent.to_str())
                .ok_or_else(|| unavailable("The fresh session directory cannot be preserved"))?
                .to_owned(),
        ]);
    }
    let execution = if provider != Provider::Codex {
        let (durable, execution) = crate::model::agent_recovery::native_environment(
            &process,
            explicit_environment,
            transient_environment,
        )
        .map_err(retryable_unavailable)?;
        recipe.environment = durable;
        Some(execution)
    } else {
        None
    };
    // The hint and conversion agree on durable configuration; proven transient
    // credentials travel separately to the replacement ProcessSpec.
    let hint = if fresh.is_some() {
        crate::model::agent_recovery::observed_hint_from_launch(&recipe)
    } else {
        crate::model::agent_recovery::hint_from_launch(&recipe)
    }.ok_or_else(|| unavailable("The native launch cannot be saved as a bounded recovery hint; the source has not been stopped"))?;
    let current = handle
        .observe_conversation()
        .map_err(retryable_unavailable)?;
    if current.agent.as_ref() != Some(&process) || current.reported_session != reported {
        return Err(error(
            "The foreground conversation changed while it was being resolved; retry",
        ));
    }
    Ok((process, recipe, id, Some(hint), fresh, execution))
}
fn stop_source(
    handle: &crate::terminal::TerminalHandle,
    frozen: &mut crate::terminal::UpgradeSnapshot,
) -> Result<(), ProtocolError> {
    frozen.stop().map_err(retryable_unavailable)?;
    if !handle.is_completed()
        && let Err(failure) = handle.shutdown()
        && !handle.is_completed()
    {
        return Err(super::state::send_error(failure));
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while !handle.is_completed() {
        if Instant::now() >= deadline {
            return Err(retryable_unavailable(
                "CLI shutdown did not complete in ten seconds; source evidence is retained",
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn confirm_fresh_session(
    handle: &Handle,
    launch: &mut chat::Launch,
    deadline: Instant,
    cancelled: impl Fn() -> bool,
) -> Result<(), ProtocolError> {
    loop {
        if cancelled() {
            return Err(retryable_unavailable(
                "Fresh chat handoff was cancelled; the source terminal is retained",
            ));
        }
        if handle.is_completed() {
            return Err(retryable_unavailable(
                "The fresh native provider exited before its identity was confirmed; the source terminal is retained",
            ));
        }
        if let Some(id) = handle.confirmed_session_id() {
            launch.session_id = Some(id);
            return launch.terminal_recipe().map(|_| ()).ok_or_else(|| unavailable(
                "The fresh provider reported an unresumable identity; the source terminal is retained",
            ));
        }
        if Instant::now() >= deadline {
            return Err(retryable_unavailable(
                "The fresh provider did not confirm its conversation identity; the source terminal is retained",
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Start the exact provider first. The resume caller publishes the new
/// pane and agent binding after the paired terminal starts successfully.
pub(super) fn start_for_paired_resume(
    host: &SharedHost,
    client: ClientId,
    session: Session,
) -> Result<ServerResponse, ProtocolError> {
    let session = normalize_start_session(host, session)?;
    start(host, client, session, None, false, None, Default::default())
}

/// Start a provider replacing a completed local chat record that still owns
/// its exit failure under `session.id`, preserving subscribers and leaving the
/// failed record intact if restart fails.
pub(super) fn start_replacing_completed(
    host: &SharedHost,
    client: ClientId,
    session: Session,
) -> Result<ServerResponse, ProtocolError> {
    let session = normalize_start_session(host, session)?;
    let id = session.id;
    let replacing = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .chats
            .get(&id)
            .filter(|record| {
                record.handle().is_completed()
                    && record.handle().actor_identity().is_none()
                    && !record.handle().is_read_only_history()
                    && !record.returning_terminal()
                    && session.proof.as_ref() == Some(state.proof())
                    && record.session().launch.provider == session.launch.provider
                    && record.session().launch.recipe == session.launch.recipe
                    && record.handle().session_id() == session.launch.session_id
            })
            .map(CloseTarget::from_record)
    };
    let start = start_publishing(
        host,
        client,
        session,
        None,
        false,
        None,
        Default::default(),
        None,
        None,
        None,
        None,
        None,
        replacing.as_ref(),
    )?;
    let (response, published) = start.into_response(host)?;
    finish_start(host, id, &response);
    // An agent follows only a start that no longer holds its reservation.
    drop(published);
    if let Some(started) = host.chat_presentation().session(id) {
        super::agent_execution::follow_restart(host, &started);
    }
    Ok(response)
}

/// The exact worker the boot pass launched. A named retained resume still
/// has to authenticate its conversation before the saved pane can follow it.
pub(super) enum BootProvider {
    Published(Box<PublishedStart>),
    Confirming(Box<RetainedStart>),
}

pub(super) struct PublishedStart {
    pub(super) handle: Handle,
    admission: Option<capacity::Reservation>,
}

pub(super) fn start_for_boot_resume(
    host: &SharedHost,
    client: ClientId,
    session: Session,
    paired: bool,
) -> Result<(Session, Option<BootProvider>), ProtocolError> {
    let session = normalize_start_session(host, session)?;
    let id = session.id;
    let start = start_publishing(
        host,
        client,
        session,
        None,
        false,
        None,
        Default::default(),
        None,
        None,
        None,
        None,
        None,
        None,
    )?;
    match start {
        StartPublication::Attached(response, published) => {
            finish_start(host, id, &response);
            let ServerResponse::ChatAttached { session, .. } = response else {
                return Err(unavailable(
                    "The daemon answered the start with something else",
                ));
            };
            if !paired {
                super::agent_execution::follow_published_restart(
                    host,
                    &session,
                    published.as_ref(),
                );
            }
            Ok((
                session,
                published.map(|worker| BootProvider::Published(Box::new(worker))),
            ))
        }
        // The exact chat remains reserved until confirmation. This keeps
        // ordinary attachments from taking an unconfirmed worker.
        StartPublication::Confirming(pending) => Ok((
            pending.source.clone(),
            Some(BootProvider::Confirming(pending)),
        )),
    }
}

impl PublishedStart {
    pub(super) fn permits_adoption(&self, state: &HostState, record: &Record) -> bool {
        record.handle().same_attachment(&self.handle)
            && self
                .admission
                .as_ref()
                .is_some_and(|admission| admission.holds(state, record.session().id))
    }

    pub(super) fn release(&mut self) {
        drop(self.admission.take());
    }

    /// Keep the launch reservation through exact cleanup so a window
    /// cannot take over the failed worker between observation and close.
    pub(super) fn close_failed(
        &mut self,
        host: &SharedHost,
        id: TerminalId,
        client: ClientId,
    ) -> Result<(), ProtocolError> {
        let target = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            let Some(record) = state
                .chats
                .get(&id)
                .filter(|record| record.handle().same_attachment(&self.handle))
            else {
                return Ok(());
            };
            CloseTarget {
                only_subscriber: Some(client),
                ..CloseTarget::capture(&state, record)?
            }
        };
        close_captured_with_startup(host, target, self.admission.take(), false).map(|_| ())
    }
}

fn start(
    host: &SharedHost,
    client: ClientId,
    session: Session,
    source: Option<HostSessionProof>,
    terminate_source: bool,
    selection: Option<PendingBinding>,
    execution_environment: crate::terminal_ipc::ChatExecutionEnvironment,
) -> Result<ServerResponse, ProtocolError> {
    start_with_execution(
        host,
        client,
        session,
        source,
        terminate_source,
        selection,
        execution_environment,
        None,
        None,
        None,
    )
}

#[cfg(test)]
pub(super) fn start_execution(
    host: &SharedHost,
    client: ClientId,
    session: Session,
    context: Arc<chat::protocol::ExecutionContext>,
) -> Result<ServerResponse, ProtocolError> {
    start_with_execution(
        host,
        client,
        session,
        None,
        false,
        None,
        Default::default(),
        Some(context),
        None,
        None,
    )
}

pub(super) fn start_execution_fenced(
    host: &SharedHost,
    client: ClientId,
    session: Session,
    context: Arc<chat::protocol::ExecutionContext>,
    launch_fence: Option<LaunchFence<'_>>,
) -> Result<ServerResponse, StartExecutionError> {
    start_with_execution_fenced(
        host,
        client,
        session,
        None,
        false,
        None,
        Default::default(),
        Some(context),
        None,
        None,
        launch_fence,
    )
}

/// Whether an earlier daemon can have run `provider` in itself. Since then each
/// conversation has a helper, as those of the others always had.
pub(super) fn ran_in_daemon(provider: Provider) -> bool {
    matches!(
        provider,
        Provider::Antigravity | Provider::Muse | Provider::Omp
    )
}

/// Discovery can route an old presentation descriptor to recovery, but grants
/// no launch authority. Recovery authenticates the complete issued descriptor
/// with the holder before attaching, and never falls back to recipe execution.
pub(super) fn has_native_owner(session: &Session) -> Result<bool, ProtocolError> {
    use crate::daemon::holder_registry::{self as registry, Kind};
    let directory = registry::directory(Kind::Native).map_err(retryable_unavailable)?;
    let socket = registry::socket(&directory, session.id);
    let record = registry::execution_record(&socket).map_err(|failure| {
        retryable_unavailable(format!("Cannot read holder record: {failure}"))
    })?;
    let Some(record) = record else {
        return Ok(false);
    };
    if record.kind == Kind::Native
        && (record.application == crate::instance::APPLICATION_ID
            || registry::production_role_pair(&record.application, crate::instance::APPLICATION_ID))
    {
        let boot = crate::daemon::read_boot_id()
            .map_err(|error| retryable_unavailable(format!("Cannot read kernel boot: {error}")))?;
        let recorded = record.boot.as_str();
        if !recorded.is_empty()
            && recorded.len() <= 128
            && recorded == recorded.trim()
            && record.boot != boot
        {
            return Ok(false);
        }
    }
    let Some(record) = registry::recovery_candidate(&socket, Kind::Native)
        // Unsupported retained protocols still own this allocation. Discovery
        // fences launch; only authenticated recovery may interpret its version.
        .map_err(retryable_unavailable)?
    else {
        return Ok(false);
    };
    let abandoned = if session.launch.provider == Provider::Codex {
        chat::runtime::codex_execution_abandoned(&record.holder, &record.root)
    } else {
        chat::runtime::retained_actor_abandoned(&record.holder, &record.root)
    }
    .map_err(retryable_unavailable)?;
    Ok(!abandoned)
}

/// Whether `session`'s complete proof names a kernel boot other than this one,
/// which proves every process it named is gone.
pub(super) fn from_earlier_boot(host: &SharedHost, session: &Session) -> bool {
    let boot = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .boot_id
        .clone();
    session
        .proof
        .as_ref()
        .is_some_and(|saved| saved.is_complete() && saved.boot_id != boot)
}

/// Holds a lost agent's allocation while its close commits, once nothing could
/// be running under it: no owner, no start, handoff or close in flight, no
/// live paired terminal or console, and no capability issued in this boot.
/// Start registers its capability before adoption rebinds the agent, so the
/// agent's old proof alone is not enough. A Start admitted while this is held
/// is refused as already starting or closing.
pub(super) struct LostHolderFence(#[allow(dead_code)] capacity::Reservation);

pub(super) fn fence_lost_holder(
    host: &SharedHost,
    session: &Session,
    console: Option<&crate::model::TerminalSession>,
) -> Result<LostHolderFence, String> {
    const REFUSED: &str =
        "A provider may be running for this agent since the computer restarted; it was not closed";
    let fence =
        reserve_quiet_allocation(host, session, console).map_err(|()| REFUSED.to_owned())?;
    let boot = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .boot_id
        .clone();
    let authority = super::agent_execution::registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .retained_agent_authority_source(session.id)?;
    let issued_now = authority.is_some_and(|stored| match stored {
        crate::agent_execution::HostedSession::Chat(stored) => stored
            .proof
            .as_ref()
            .is_none_or(|proof| proof.boot_id == boot),
        crate::agent_execution::HostedSession::Terminal(_) => true,
    });
    if issued_now {
        return Err(REFUSED.into());
    }
    Ok(LostHolderFence(fence))
}

/// Reserve `session`'s allocation for a close that ends nothing itself, once
/// nothing in this daemon holds it or the terminals that belong with it (its
/// paired CLI view and an agent's console): no resident or live terminal, no
/// start, handoff or close in flight, and no discovery record of a holder.
/// The reservation comes first, so a Start cannot begin between these checks
/// and the close; discovery is read only after it is held.
fn reserve_quiet_allocation(
    host: &SharedHost,
    session: &Session,
    console: Option<&crate::model::TerminalSession>,
) -> Result<capacity::Reservation, ()> {
    let fence = reserve_unhosted_allocation(host, session, console)?;
    let terminals = session
        .terminal
        .as_deref()
        .into_iter()
        .chain(console)
        .map(|terminal| terminal.id)
        .collect::<Vec<_>>();
    use crate::daemon::holder_registry::{self as registry, Kind};
    let terminal_owner = |id: &TerminalId| {
        registry::directory(Kind::Terminal)
            .and_then(|directory| {
                registry::recovery_candidate(&registry::socket(&directory, *id), Kind::Terminal)
            })
            // An unreadable record still claims the terminal.
            .map_or(true, |record| record.is_some())
    };
    if has_native_owner(session).unwrap_or(true) || terminals.iter().any(terminal_owner) {
        return Err(());
    }
    Ok(fence)
}

/// Reserve before execution inspection. In-memory owners, pending transitions
/// and terminals still fence the allocation; the caller must classify kernel
/// and registry evidence before treating this reservation as an ended pane.
fn reserve_unhosted_allocation(
    host: &SharedHost,
    session: &Session,
    console: Option<&crate::model::TerminalSession>,
) -> Result<capacity::Reservation, ()> {
    let mut terminals: Vec<TerminalId> = session
        .terminal
        .as_deref()
        .into_iter()
        .chain(console)
        .map(|terminal| terminal.id)
        .collect();
    terminals.sort();
    terminals.dedup();
    let fence = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        // A terminal counts from its spawn reservation until its teardown
        // completes, and a chat while any record of its process remains.
        let held = |id: &TerminalId| {
            state.hosts_chat(*id) || terminal_claim_pending(&state, *id) || state.is_live(id)
        };
        if state.shutting_down() || held(&session.id) || terminals.iter().any(held) {
            return Err(());
        }
        capacity::Reservation::closing(host, &mut state, session).map_err(|_| ())?
    };
    Ok(fence)
}

/// What a pane's Close asks of a conversation with no resident actor. An agent
/// lost with an earlier boot ends as an agent. A plain retained
/// conversation an earlier boot left, with no owner, agent or launch, has
/// nothing to close. Everything else needs its exact close receipt.
pub(super) fn close_retained_from_pane(host: &SharedHost, session: &Session) -> Result<(), String> {
    if retained_actor::has_local_startup(host, session.id) {
        return native_cleanup::close_from_pane(host, session);
    }
    if super::agent_execution::close_lost_agent_from_pane(host, session)? {
        return Ok(());
    }
    let plain = session.native_continuity.is_retained_actor()
        && from_earlier_boot(host, session)
        // An owner or resident has something to close, through its receipt.
        && !has_native_owner(session).map_err(|error| error.message)?
        && !host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chats
            .contains_key(&session.id)
        && super::agent_execution::registry(host).is_ok_and(|registry| {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            registry
                .agent_for_session(session.id)
                .is_ok_and(|agent| agent.is_none())
                && registry
                    .has_agent_launch_for_session(session.id)
                    .is_ok_and(|pending| !pending)
        });
    if plain {
        const CHANGED: &str = "The conversation is starting or changing; it was not closed";
        // A Start can own this allocation before publishing a resident or a
        // helper. Hold the same reservation through the final no-op decision;
        // observing an empty resident map alone does not settle that Start.
        let _fence =
            reserve_quiet_allocation(host, session, None).map_err(|()| CHANGED.to_owned())?;
        let registry = super::agent_execution::registry(host)?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        if registry.agent_for_session(session.id)?.is_some()
            || registry.has_agent_launch_for_session(session.id)?
        {
            return Err(CHANGED.into());
        }
        return Ok(());
    }
    native_cleanup::close_from_pane(host, session)
}

/// Settles the Close of a conversation whose native owner ended without a
/// close receipt, once nothing of it can still run. Exact cleanup comes here
/// when it has nothing left to act on: a Codex conversation with no pending
/// close, receipt or live holder record, or whose pending close settled
/// without a receipt, and a retained Claude actor that exited without its
/// verified retirement. The caller holds the conversation's close claim, and
/// removes a finished resident once this succeeds.
///
/// A recorded terminal conversation is writer evidence even without a pane
/// marker (for example, a CLI resumed against the shared Codex daemon). A
/// terminal still spawning counts: its CLI may start at any moment.
fn codex_terminal_owner(state: &HostState, session: &Session) -> Option<TerminalId> {
    let id = session.launch.session_id.as_deref()?;
    state
        .terminals
        .iter()
        .filter(|(_, record)| !record.handle.is_completed())
        .find_map(|(terminal_id, record)| {
            terminal_runs_codex_conversation(&record.session, id).then_some(*terminal_id)
        })
        .or_else(|| state.spawning_codex_conversation(id))
}

/// Whether `terminal` runs Codex's CLI on `conversation`, by its observed
/// launch or, before one is observed, its recipe.
pub(super) fn terminal_runs_codex_conversation(
    terminal: &crate::model::TerminalSession,
    conversation: &str,
) -> bool {
    let observed = terminal
        .resume_hint
        .as_deref()
        .and_then(crate::model::agent_recovery::observed_launch_from_hint);
    let recipe = observed.as_ref().unwrap_or(&terminal.launch);
    (Provider::from_program(&recipe.program) == Some(Provider::Codex)
        || Provider::recognize_launch(recipe) == Some(Provider::Codex))
        && recipe.arguments.iter().any(|arg| {
            arg == conversation
                || arg
                    .split_once('=')
                    .is_some_and(|(_, value)| value == conversation)
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SharedCodexService {
    Missing,
    Stopped,
    Listening,
    Unknown,
}

/// Probe the exact shared transport both preparation and fallback would use.
/// The adapter owns any verified short alias until the probe has completed.
/// Only an absent entry or ConnectionRefused proves this endpoint unserved;
/// unreadable/replaced evidence and every other connection failure stay unknown.
fn shared_codex_service(
    launch: &chat::Launch,
    before_probe: impl FnOnce() -> Result<(), ProtocolError>,
) -> Result<SharedCodexService, ProtocolError> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let Some(shared) = chat::protocol::codex::shared_daemon_socket(launch) else {
        return Ok(SharedCodexService::Unknown);
    };
    let endpoint = match std::fs::metadata(&shared) {
        Ok(endpoint) if endpoint.file_type().is_socket() => endpoint,
        Err(failure) if failure.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SharedCodexService::Missing);
        }
        _ => return Ok(SharedCodexService::Unknown),
    };
    before_probe()?;
    let (spec, _adapter) = match chat::protocol::codex::create_for_start(launch) {
        Ok(created) => created,
        Err(failure) => {
            if !std::fs::metadata(&shared).is_ok_and(|now| {
                now.file_type().is_socket()
                    && now.dev() == endpoint.dev()
                    && now.ino() == endpoint.ino()
            }) {
                return Ok(SharedCodexService::Unknown);
            }
            return Err(setup_error(failure));
        }
    };
    let service = match &spec.transport {
        chat::protocol::TransportSpec::UnixWebSocket {
            socket,
            device,
            inode,
        } if *device == endpoint.dev() && *inode == endpoint.ino() => {
            match crate::agent::observe::socket::connect(socket, *device, *inode) {
                Ok(_) => SharedCodexService::Listening,
                Err(failure) if failure.not_listening => SharedCodexService::Stopped,
                Err(_) => SharedCodexService::Unknown,
            }
        }
        _ => SharedCodexService::Unknown,
    };
    // Refusal is not a post-connect identity proof. In particular, replacing
    // the published endpoint before or during the probe must not turn another
    // socket's ConnectionRefused into authority to start a private server.
    Ok(
        if std::fs::metadata(&shared).is_ok_and(|now| {
            now.file_type().is_socket()
                && now.dev() == endpoint.dev()
                && now.ino() == endpoint.ino()
        }) {
            service
        } else {
            SharedCodexService::Unknown
        },
    )
}

/// A proofless history selection can join the account's live shared daemon
/// without retiring an old pane. This grants no replacement-writer authority:
/// Start receives the unchanged bare descriptor and rechecks the endpoint.
fn prepare_shared_codex_join(host: &SharedHost, source: &Session) -> Result<bool, ProtocolError> {
    if source.launch.provider != Provider::Codex
        || source.proof.is_some()
        || source.terminal.is_some()
        || source.owned_codex_listener.is_some()
        || source.native_continuity != chat::NativeContinuity::ReconnectOnly
        || source.launch.session_id.is_none()
    {
        return Ok(false);
    }
    let process_launch = prepare_native_process_launch(
        &source.launch,
        Some(crate::model::agent_recovery::fresh_native_environment(
            Provider::Codex,
            false,
        )),
        &BTreeMap::new(),
        None,
    )?;
    Ok(shared_codex_service(&process_launch, || {
        // Preserve Start's recorded-selector, effective account and directory
        // checks before constructing/probing a potential shared transport.
        super::account_lifecycle::ensure_launch(
            host,
            &source.launch.recipe.working_directory,
            &source.launch.recipe.environment,
            &Default::default(),
            true,
        )?;
        super::account_lifecycle::ensure_launch_at_directory(
            host,
            &process_launch.recipe.working_directory,
            &process_launch.recipe.environment,
            &process_launch.recipe.unset_environment,
            false,
            None,
        )?;
        super::account_lifecycle::ensure_launch(
            host,
            &process_launch.recipe.working_directory,
            &process_launch.recipe.environment,
            &process_launch.recipe.unset_environment,
            false,
        )
    })? == SharedCodexService::Listening)
}

/// Read the same execution evidence for checkpoint restore, restart and
/// picker preparation, preserving the diagnostic for unreadable evidence.
pub(super) fn require_ended_codex_execution(
    host: &SharedHost,
    session: &Session,
    boot: &crate::model::BootId,
) -> std::io::Result<()> {
    let launch = prepare_native_process_launch(
        &session.launch,
        Some(crate::model::agent_recovery::fresh_native_environment(
            Provider::Codex,
            false,
        )),
        &BTreeMap::new(),
        None,
    )
    .map_err(|failure| std::io::Error::other(failure.message))?;
    require_ended_codex_execution_for_launch(host, session, boot, &launch)
}

/// The process launch may add the effective account home without changing the
/// saved descriptor whose old execution must be proved ended.
fn require_ended_codex_execution_for_launch(
    host: &SharedHost,
    session: &Session,
    boot: &crate::model::BootId,
    launch: &chat::Launch,
) -> std::io::Result<()> {
    use super::upgrade_inspect::{CodexExecution, codex_execution};
    {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(id) = codex_terminal_owner(&state, session) {
            return Err(std::io::Error::other(format!(
                "Codex is still running this conversation in terminal {id}. Close that terminal, then try again."
            )));
        }
        // Holders only publish records when recovery was enabled. Older and
        // in-process consoles can lack them, so a live paired console remains
        // unproved even if its CLI has not recorded a conversation ID yet.
        // Check current state rather than the saved descriptor: once its
        // terminal is gone, a clean kernel/holder scan can prove it ended.
        if session.terminal.as_ref().is_some_and(|terminal| {
            state
                .terminals
                .get(&terminal.id)
                .is_some_and(|record| !record.handle.is_completed())
        }) {
            return Err(std::io::Error::other(
                "The paired Codex console is still live; its conversation could not be checked. Close that terminal, then try again.",
            ));
        }
    }
    let execution = match codex_execution(session, boot) {
        CodexExecution::Ended => match launch.session_id.as_deref() {
            Some(thread) => match codex_owners::writer(
                chat::protocol::codex::thread_writer_lock(launch, thread).as_deref(),
                thread,
            ) {
                Ok(Some(writer)) => {
                    return Err(std::io::Error::other(running_codex_process(writer.pid)));
                }
                Ok(None) => CodexExecution::Ended,
                Err(reason) => {
                    return Err(std::io::Error::new(
                        reason.kind(),
                        unproved_codex_execution(&reason.to_string()),
                    ));
                }
            },
            None => CodexExecution::Ended,
        },
        execution => execution,
    };
    let message = match execution {
        CodexExecution::Ended => return Ok(()),
        CodexExecution::Running { pid: Some(pid), .. } => running_codex_process(pid),
        CodexExecution::Running { pid: None, socket } => format!(
            "Codex is still serving this conversation at {}. Stop that server, then try again.",
            socket.display()
        ),
        CodexExecution::RetainedProcesses =>
            "The previous Codex execution still has live processes. Wait for them to finish, then try again.".into(),
        CodexExecution::Unproved { reason }
            if reason == super::upgrade_inspect::CODEX_PROCESS_STARTING =>
        {
            "A process was still starting; try again in a moment.".into()
        }
        CodexExecution::Unproved { reason } => unproved_codex_execution(&reason),
    };
    Err(std::io::Error::other(message))
}

fn unproved_codex_execution(reason: &str) -> String {
    format!(
        "The old Codex execution could not be checked: {reason}. This conversation was not restarted. Restore access to this evidence and try again."
    )
}

fn running_codex_process(pid: impl std::fmt::Display) -> String {
    format!(
        "Codex is still running this conversation (process {pid}). Stop process {pid}, then try again."
    )
}

/// Admit a replacement writer using the original descriptor, then retire only
/// ended discovery under the caller's allocation reservation.
fn prepare_codex_restart(
    host: &SharedHost,
    session: &Session,
    boot: &crate::model::BootId,
    launch: &chat::Launch,
) -> std::io::Result<()> {
    use crate::daemon::holder_registry::{self as registry, Kind};
    use std::os::unix::fs::MetadataExt;
    if session.launch.session_id.is_none() {
        return Ok(());
    }
    require_ended_codex_execution_for_launch(host, session, boot, launch)?;
    let directory = registry::directory(Kind::Native).map_err(std::io::Error::other)?;
    let control = registry::socket(&directory, session.id);
    let record = registry::execution_record(&control)?;
    if let Some(record) = &record
        && record.boot == *boot
        && !chat::runtime::codex_execution_abandoned(&record.holder, &record.root)
            .map_err(std::io::Error::other)?
    {
        return Err(std::io::Error::other(
            "A Codex holder appeared during restart; try again",
        ));
    }
    // A crashed holder may leave its control socket with or without a
    // record. Retire the stopped inode before its successor binds it.
    let entry = match std::fs::symlink_metadata(&control) {
        Ok(entry) => Some(entry),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if let Some(entry) = entry {
        // Holder paths can exceed sun_path; use the same pinned directory
        // address as their bind, with a nonblocking, inode-checked probe.
        let stopped = registry::with_socket_address(&control, |address| {
            match crate::agent::observe::socket::connect(address, entry.dev(), entry.ino()) {
                Ok(_) => Ok(false),
                Err(error) if error.not_listening => Ok(true),
                Err(error) => Err(std::io::Error::other(format!(
                    "Cannot inspect holder control socket: {}",
                    String::from(error)
                ))),
            }
        })?;
        if !stopped {
            return Err(std::io::Error::other(
                "A Codex holder is still serving this pane; try again",
            ));
        }
        if std::fs::symlink_metadata(&control)
            .is_ok_and(|current| current.dev() == entry.dev() && current.ino() == entry.ino())
        {
            std::fs::remove_file(&control)?;
        }
    }
    if let Some(record) = record {
        record.remove_record(&directory)?;
    }
    Ok(())
}

pub(super) fn require_unreserved_terminals(
    state: &HostState,
    session: &Session,
) -> Result<(), ProtocolError> {
    state.ensure_retention_available(&[session.id])?;
    if let Some(terminal) = &session.terminal {
        state.ensure_retention_available(&[terminal.id])?;
    }
    // Failed retirement remains readable/retryable, but it is not permission
    // to install a new native writer over unconfirmed original cleanup.
    for id in std::iter::once(session.id).chain(session.terminal.as_ref().map(|source| source.id)) {
        if state.terminal_retirements.get(&id).is_some_and(|entry| {
            state
                .terminals
                .get(&id)
                .is_some_and(|record| record.handle.same_worker(&entry.handle))
        }) {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "Terminal retirement remains unconfirmed; explicitly retry its close before starting a native writer",
                true,
            ));
        }
    }
    Ok(())
}

/// Starts admitted before explicit close reserved its probe may still own an
/// unpublished actor. Keep the original terminal until that claim settles.
pub(super) fn terminal_claim_pending(state: &HostState, terminal: TerminalId) -> bool {
    let claims = |session: &Session| {
        session.id == terminal
            || session
                .terminal
                .as_ref()
                .is_some_and(|source| source.id == terminal)
    };
    state.chat_spawning.all().any(claims)
        || state
            .native_actor_startups
            .values()
            .any(|startup| claims(&startup.source) || claims(&startup.requested))
        || state
            .native_closing
            .values()
            .any(|closing| claims(closing.source()))
        || state.chat_handoffs.contains_key(&terminal)
}

pub(super) fn shared_removal_in_transition(
    state: &HostState,
    before: &crate::workspace_model::views::Pane,
) -> bool {
    let crate::model::CardKind::Chat(source) = &before.kind else {
        unreachable!("chat removal source")
    };
    let claims = |session: &crate::chat::Session| {
        session.id == source.id
            || session
                .terminal
                .as_ref()
                .is_some_and(|terminal| terminal.id == source.id)
    };
    let same = |session: &crate::chat::Session| {
        crate::workspace_model::views::same_removal_source(
            before,
            &crate::workspace_model::views::Pane {
                kind: crate::model::CardKind::Chat(session.clone()),
                ..before.clone()
            },
        )
    };
    state.chat_bindings.contains_key(&source.id)
        || state.chat_handoffs.contains_key(&source.id)
        || state
            .chat_spawning
            .all()
            .filter(|session| claims(session))
            .any(|session| {
                // An explicit Close's pane may name the conversation as it
                // started or as its provider has named it since.
                state
                    .chat_close_reservations
                    .get(&session.id)
                    .is_none_or(|removal| {
                        removal.source != *session || !(same(session) || same(&removal.current))
                    })
            })
        || state
            .native_actor_startups
            .values()
            .any(|startup| claims(&startup.source) || claims(&startup.requested))
        || state.native_closing.values().any(|closing| {
            claims(closing.source()) && !(same(closing.source()) || same(closing.named()))
        })
}

/// Why a native start that built its provider may no longer publish it.
///
/// Shutdown, a reserved terminal and a new daemon proof are transient, and a
/// chat that gained a live owner can be attached instead, as at entry: all are
/// retryable. Only a lost reservation means another action took this start
/// over, which repeating it cannot undo.
fn publication_refusal(
    state: &HostState,
    session: &Session,
    proof: &HostSessionProof,
    reservation_id: TerminalId,
    reservation: &Session,
    replacing_completed: Option<&CloseTarget>,
) -> Option<ProtocolError> {
    const MESSAGE: &str = "Native startup ownership changed before attachment publication";
    let transient = state.shutting_down()
        || require_unreserved_terminals(state, session).is_err()
        || state.proof() != proof
        || state.chats.get(&session.id).is_some_and(|current| {
            current.handle().owns_work()
                && !replacing_completed.is_some_and(|owner| owner.replaces_completed(current))
        });
    if transient {
        Some(retryable_unavailable(MESSAGE))
    } else if state.chat_spawning.get(&reservation_id) != Some(reservation) {
        Some(unavailable(MESSAGE))
    } else {
        None
    }
}

/// A named Codex conversation can share its server with a CLI view. The
/// terminal must use a remote transport so it never opens its own writer.
pub(super) fn can_reopen_codex_terminal(session: &Session) -> bool {
    session.launch.provider == Provider::Codex
        && session.launch.terminal_recipe().is_some()
        && session
            .launch
            .recipe
            .arguments
            .iter()
            .any(|arg| arg == "--remote" || arg.starts_with("--remote="))
}

pub(super) fn reopen_codex_terminal(
    host: &SharedHost,
    client: ClientId,
    started: &Session,
    expected: Option<&Handle>,
) -> Result<Session, ProtocolError> {
    super::account_lifecycle::ensure_idle(host)?;
    let (owners, closing, session, recipe) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state
            .chats
            .get_mut(&started.id)
            .ok_or_else(|| retryable_unavailable("The resumed Codex provider is unavailable"))?;
        if !crate::agent_execution::same_chat_process(&record.session(), started)
            || expected.is_some_and(|handle| !record.handle().same_actor(handle))
            || !record.provider_running()
            || record.handle().is_close_only()
            || record.handle().confirmed_session_id() != started.launch.session_id
        {
            return Err(retryable_unavailable(
                "The exact resumed Codex provider is unavailable",
            ));
        }
        record.stream().subscribers.entry(client).or_insert(false);
        let record = &state.chats[&started.id];
        let session = record.current_session();
        if !can_reopen_codex_terminal(&session) {
            return Err(unavailable(
                "The resumed Codex conversation has no shared server for its terminal",
            ));
        }
        // The thread, which this resumes, holds the mode its chat is in.
        let recipe = session
            .launch
            .terminal_recipe_with_permission_mode(None)
            .map_err(unavailable)?;
        let owners = paired_close::Owners::capture(&state, record)?;
        let closing = capacity::Reservation::closing(host, &mut state, &session)?;
        (owners, closing, session, recipe)
    };
    let ServerResponse::ChatTerminal {
        session: terminal, ..
    } = codex_terminal_view(host, client, owners, &closing, session, recipe, false)?
    else {
        unreachable!("opening a Codex CLI view returns its paired terminal");
    };
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    let record = attached(&state, client, started.id)?;
    if !crate::agent_execution::same_chat_process(&record.session(), started)
        || expected.is_some_and(|handle| !record.handle().same_actor(handle))
        || !record.session().terminal.as_ref().is_some_and(|source| {
            matches_paired_terminal(&terminal, source, state.proof())
                && state.terminals.get(&source.id).is_some_and(|live| {
                    !live.handle.is_completed()
                        && record
                            .paired_terminal
                            .as_ref()
                            .is_some_and(|worker| worker.same_worker(&live.handle))
                })
        })
    {
        return Err(retryable_unavailable(
            "The resumed Codex terminal changed while it was attached",
        ));
    }
    Ok(record.current_session())
}

/// Verify that a converted terminal cannot still write the conversation
/// before restarting its native provider. A reconnect-only chat has no
/// holder retirement to prove this for it.
pub(super) fn require_ended_resume_terminal(
    host: &SharedHost,
    terminal: &crate::model::TerminalSession,
    proof: &HostSessionProof,
    earlier_boot: bool,
) -> Result<(), String> {
    use crate::{daemon::holder_registry as registry, model::TerminalContinuity};
    {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.is_live(&terminal.id) {
            return Err(format!(
                "Terminal {} still holds this conversation",
                terminal.id
            ));
        }
    }
    let directory = registry::directory(registry::Kind::Terminal)?;
    let socket = registry::socket(&directory, terminal.id);
    if registry::execution_record(&socket)
        .map_err(|error| error.to_string())?
        .is_some_and(|record| {
            record.kind != registry::Kind::Terminal || record.boot == proof.boot_id
        })
    {
        return Err(format!(
            "The holder for terminal {} is still available for recovery",
            terminal.id
        ));
    }
    let earlier_terminal = terminal
        .continuity
        .live_proof()
        .map_or(earlier_boot, |saved| {
            saved.is_complete() && saved.boot_id != proof.boot_id
        });
    if earlier_terminal
        || matches!(
            terminal.continuity,
            TerminalContinuity::Exited { .. }
                | TerminalContinuity::RelaunchAvailable {
                    last_exit: Some(_),
                    ..
                }
        )
    {
        return Ok(());
    }
    Err(format!(
        "The previous process in terminal {} has no confirmed exit. Close or recover that terminal before resuming",
        terminal.id
    ))
}

/// The console the agent of `chat` still records although its thread has none:
/// a view that was put away before the one meant to replace it could start.
/// None while a holder may still run it, or where the agent has another's.
pub(in crate::host) fn ended_codex_console(
    registry: &Mutex<super::model::Registry>,
    chat: TerminalId,
) -> Result<Option<crate::model::TerminalSession>, String> {
    let console = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_for_session(chat)?
        .and_then(|agent| agent.console)
        .filter(|console| console.id == chat);
    if console.is_some()
        && crate::close_proof::holder_of_kind(chat, crate::daemon::holder_registry::Kind::Terminal)?
            .is_some()
    {
        return Ok(None);
    }
    Ok(console)
}

/// Attach a CLI view without stopping the server-owned thread or its native
/// connection. Both descriptors retain the same daemon-owned session ID.
fn codex_terminal_view(
    host: &SharedHost,
    client: ClientId,
    mut owners: paired_close::Owners,
    closing: &capacity::Reservation,
    mut session: Session,
    recipe: crate::model::LaunchRecipe,
    switch_view: bool,
) -> Result<ServerResponse, ProtocolError> {
    let chat_id = session.id;
    let handle = owners.target.handle.clone();
    let registry = super::agent_execution::registry(host).ok();
    let previous_console = match session.terminal.clone() {
        Some(console) => Some(*console),
        None => registry
            .as_deref()
            .map(|registry| ended_codex_console(registry, chat_id))
            .transpose()
            .map_err(unavailable)?
            .flatten(),
    };
    let completed = {
        // The registry lock and its write turn precede the host lock.
        let mut store = registry
            .as_deref()
            .map(super::model::Registry::lock_for_host_writes);
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        require_unreserved_terminals(&state, &session)?;
        owners.require_locked(&state, closing)?;
        let record = attached(&state, client, chat_id)?;
        if !owners.target.matches(record) {
            return Err(unavailable(
                "The thread changed while opening its CLI view.",
            ));
        }
        if let Some(terminal) = &record.session().terminal
            && let Some(live) = state.terminals.get(&terminal.id)
            && !live.handle.is_completed()
        {
            if !record
                .paired_terminal
                .as_ref()
                .is_some_and(|paired| paired.same_worker(&live.handle))
            {
                return Err(unavailable(
                    "The CLI view was replaced; it is not owned by this thread.",
                ));
            }
            let terminal = state.descriptor(client, terminal.id)?.session;
            let response = ServerResponse::ChatTerminal {
                chat_id,
                session: terminal.clone(),
                snapshot: handle.snapshot(None).ok_or_else(|| {
                    unavailable("Exact native snapshot is unavailable; no replacement was started")
                })?,
            };
            let changed = store
                .as_mut()
                .map(|store| store.bind_handoff_console(&session, None, &terminal, switch_view))
                .transpose()
                .map_err(unavailable)?
                .unwrap_or(false);
            drop(state);
            drop(store);
            if let Some(registry) = &registry
                && changed
            {
                super::agent_execution::announce(host, registry);
            }
            return Ok(response);
        }
        if record.returning_terminal() {
            return Err(unavailable("The CLI view is already opening."));
        }
        let completed = if let Some(terminal) = state.terminals.get(&chat_id) {
            if !terminal.handle.is_completed()
                || !record
                    .paired_terminal
                    .as_ref()
                    .is_some_and(|paired| paired.same_worker(&terminal.handle))
            {
                return Err(unavailable(
                    "This thread has a different terminal owner; it cannot be replaced.",
                ));
            }
            Some((
                state.descriptor(client, chat_id)?.session,
                terminal.handle.clone(),
                state.proof().clone(),
            ))
        } else if record.session().terminal.is_some() {
            return Err(unavailable(
                "The prior CLI owner is unavailable; explicitly close or recover it before opening another view.",
            ));
        } else {
            None
        };
        state
            .chats
            .get_mut(&chat_id)
            .expect("attached actor")
            .set_returning_terminal(true);
        completed
    };
    if let Some((source, terminal, proof)) = completed {
        let release = (|| {
            owners.require_current(host, closing)?;
            if terminal.holder_identity().is_some() {
                terminal
                    .close_with_receipt(&source, &proof)
                    .map_err(unavailable)?;
            } else {
                terminal
                    .shutdown()
                    .map_err(|error| unavailable(error.to_string()))?;
            }
            let mut unpaired = handle.confirmed_source(&session).map_err(unavailable)?;
            unpaired.terminal = None;
            handle
                .update_native_source(unpaired.clone(), None, None)
                .map_err(unavailable)?;
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            owners.require_locked(&state, closing)?;
            if !state
                .chats
                .get(&chat_id)
                .is_some_and(|record| owners.target.matches(record))
                || !state
                    .terminals
                    .get(&chat_id)
                    .is_some_and(|record| record.handle.same_worker(&terminal))
            {
                return Err(unavailable(
                    "The CLI owner changed while releasing its completed view.",
                ));
            }
            state.retire_terminal(chat_id);
            let record = state.chats.get_mut(&chat_id).expect("checked actor");
            record.set_terminal(None);
            record.paired_terminal = None;
            owners = paired_close::Owners::capture(&state, &state.chats[&chat_id])?;
            session = unpaired;
            Ok(())
        })();
        if let Err(error) = release {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            owners.require_locked(&state, closing)?;
            if let Some(record) = state
                .chats
                .get_mut(&chat_id)
                .filter(|record| owners.target.matches(record))
            {
                record.set_returning_terminal(false);
            }
            return Err(error);
        }
    }
    let terminal = crate::model::TerminalSession {
        owned_codex_listener: session.owned_codex_listener.clone(),
        recovery_origin: None,
        predecessor: None,
        id: chat_id,
        launch: recipe.clone(),
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
        resume_hint: None,
        transcript_path: None,
    };
    owners.require_current(host, closing)?;
    let spawned = super::state::spawn_codex_view_reserved(
        host,
        client,
        terminal,
        crate::terminal_ipc::TerminalSpawnOptions {
            initially_visible: false,
            ..Default::default()
        },
        Some(handle.execution_environment()),
        &TerminalViewReservation {
            kind: TerminalViewKind::Codex {
                owners: &owners,
                closing,
            },
        },
    );
    let (descriptor, paired_terminal) = match spawned {
        Ok(pair) => pair,
        Err(error) => {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            owners.require_locked(&state, closing)?;
            if let Some(record) = state
                .chats
                .get_mut(&chat_id)
                .filter(|record| owners.target.matches(record))
            {
                record.set_returning_terminal(false);
            }
            return Err(error);
        }
    };
    let mut before = session.clone();
    before.launch.session_id = handle
        .confirmed_session_id()
        .or_else(|| session.launch.session_id.clone());
    before.native_continuity = handle.native_continuity();
    let result = (|| {
        chat::protocol::align_resume_identity(&mut before.launch).map_err(unavailable)?;
        {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            owners.require_locked(&state, closing)?;
            require_unreserved_terminals(&state, &session)?;
            state.ensure_retention_available(&[descriptor.session.id])?;
            if !state
                .terminals
                .get(&chat_id)
                .is_some_and(|record| record.handle.same_worker(&paired_terminal))
            {
                return Err(unavailable("The exact CLI view changed before pairing."));
            }
            let record = state
                .chats
                .get_mut(&chat_id)
                .filter(|record| owners.target.matches(record))
                .ok_or_else(|| unavailable("The thread closed while opening its CLI view."))?;
            // Retain local cleanup ownership even if the holder acknowledgment
            // is lost. Neither owner is rediscovered through a reusable ID.
            record.set_terminal(Some(Box::new(descriptor.session.clone())));
            record.paired_terminal = Some(paired_terminal.clone());
            owners = paired_close::Owners::capture(&state, &state.chats[&chat_id])?;
        }
        let mut updated = before.clone();
        updated.terminal = Some(Box::new(descriptor.session.clone()));
        handle
            .update_native_source(updated, None, paired_terminal.holder_identity().cloned())
            .map_err(unavailable)?;
        // Ask the worker, which may take seconds, before locking anything.
        let source_process = paired_terminal.observe_agent_process();
        // The console binding is written under the host lock.
        let mut store = registry
            .as_deref()
            .map(super::model::Registry::lock_for_host_writes);
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        owners.require_locked(&state, closing)?;
        require_unreserved_terminals(&state, &session)?;
        state.ensure_retention_available(&[descriptor.session.id])?;
        if !state
            .terminals
            .get(&chat_id)
            .is_some_and(|record| record.handle.same_worker(&paired_terminal))
        {
            return Err(unavailable("The exact CLI view changed during pairing."));
        }
        let snapshot = handle.snapshot(None).ok_or_else(|| {
            unavailable("Exact native snapshot is unavailable; no replacement was started")
        })?;
        let record = state
            .chats
            .get_mut(&chat_id)
            .filter(|record| owners.target.matches(record))
            .ok_or_else(|| unavailable("The thread closed while publishing its CLI view."))?;
        let changed = store
            .as_mut()
            .map(|store| {
                store.bind_handoff_console(
                    &before,
                    previous_console.as_ref(),
                    &descriptor.session,
                    switch_view,
                )
            })
            .transpose()
            .map_err(unavailable)?
            .unwrap_or(false);
        record.set_launch_session_id(before.launch.session_id.clone());
        record.source_process = source_process;
        record.set_returning_terminal(false);
        owners = paired_close::Owners::capture(&state, &state.chats[&chat_id])?;
        state.inventory_changed();
        drop(state);
        drop(store);
        if let Some(registry) = &registry
            && changed
        {
            super::agent_execution::announce(host, registry);
        }
        Ok(ServerResponse::ChatTerminal {
            chat_id,
            session: descriptor.session.clone(),
            snapshot,
        })
    })();
    if let Err(error) = result {
        let proof = {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(record) = state
                .chats
                .get_mut(&chat_id)
                .filter(|record| owners.target.matches(record))
            {
                record.set_returning_terminal(false);
            }
            if !state
                .terminals
                .get(&chat_id)
                .is_some_and(|record| record.handle.same_worker(&paired_terminal))
            {
                return Err(unavailable(format!(
                    "{} Exact CLI ownership changed; its replacement was retained.",
                    error.message
                )));
            }
            state.proof().clone()
        };
        let cleanup = if paired_terminal.holder_identity().is_some() {
            paired_terminal.close_with_receipt(&descriptor.session, &proof)
        } else {
            paired_terminal
                .shutdown()
                .map_err(|error| error.to_string())
        };
        cleanup.map_err(|cleanup| {
            unavailable(format!(
                "{} CLI cleanup is unconfirmed: {cleanup}",
                error.message
            ))
        })?;
        // Do not forget the durable pair before the exact terminal has its
        // own teardown receipt, including if the daemon stops at this boundary.
        owners.require_current(host, closing)?;
        handle
            .update_native_source(before, None, None)
            .map_err(|rollback| {
                unavailable(format!(
                    "{} Pair rollback is unconfirmed: {rollback}",
                    error.message
                ))
            })?;
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        owners.require_locked(&state, closing)?;
        if state
            .terminals
            .get(&chat_id)
            .is_some_and(|record| record.handle.same_worker(&paired_terminal))
        {
            state.retire_terminal(chat_id);
        }
        if let Some(record) = state
            .chats
            .get_mut(&chat_id)
            .filter(|record| owners.target.matches(record))
        {
            record.set_terminal(None);
            record.paired_terminal = None;
        }
        return Err(error);
    }
    result
}

fn normalize_start_session(host: &SharedHost, session: Session) -> Result<Session, ProtocolError> {
    // Keep the exact old alias, including its allocation provenance. A
    // window can mount before the provider confirms durable support.
    if has_native_owner(&session)? {
        Ok(session)
    } else {
        Ok(client_session(host, session))
    }
}

/// Client descriptors cannot expand allocation authority beyond this daemon's
/// exact namespace or retained conversation. Checkpoint restore invokes `start`
/// directly with the daemon-owned durable source instead.
fn client_session(host: &SharedHost, mut session: Session) -> Session {
    if session.native_continuity.retains_provider() {
        // This descriptor can only enter authenticated holder adoption, which
        // checks its full retained value. The caller's TMPDIR grants no authority.
        return session;
    }
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    let retained = state
        .chats
        .get(&session.id)
        .filter(|record| {
            record.session().launch.provider == session.launch.provider
                && record.handle().session_id() == session.launch.session_id
                && record
                    .session()
                    .owned_codex_listener
                    .as_ref()
                    .is_some_and(|owned| owned.matches(session.id, &session.launch.recipe))
        })
        .and_then(|record| record.session().owned_codex_listener.clone());
    // The exact allocation namespace already authorizes this daemon to reopen
    // this endpoint, including legacy recipes. Retain its original allocator
    // across an unclean restart instead of replacing provenance with today's
    // host proof. A caller cannot extend that authority to another root.
    session.owned_codex_listener = retained.or_else(|| {
        session.owned_codex_listener.take().filter(|owned| {
            owned.matches(session.id, &session.launch.recipe)
                && state.codex_listeners.allocates(session.id, &owned.socket)
        })
    });
    if let Some(terminal) = &mut session.terminal {
        terminal.owned_codex_listener = state
            .terminals
            .get(&terminal.id)
            .filter(|record| record.session.launch == terminal.launch)
            .and_then(|record| record.session.owned_codex_listener.clone())
            .or_else(|| {
                session
                    .owned_codex_listener
                    .clone()
                    .filter(|owned| owned.matches(terminal.id, &terminal.launch))
            });
    }
    session
}

/// A named retained start has published an exact cleanup owner, but has
/// not yet proved that it opened the saved conversation. Keep its startup
/// record until confirmation or normal semantic close commits.
pub(super) struct RetainedStart {
    source: Session,
    handle: Handle,
    expected: String,
    instance: uuid::Uuid,
    context: Arc<chat::protocol::ExecutionContext>,
    admission: Option<capacity::Reservation>,
    upgrade_restart: bool,
}

impl RetainedStart {
    pub(super) fn status(&self, host: &SharedHost) -> Option<Result<(), String>> {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(error) = self.record(&state) {
            return Some(Err(error));
        }
        drop(state);
        saved_conversation_status(&self.handle, &self.expected, true)
    }

    fn wait(&mut self, host: &SharedHost) -> Result<ServerResponse, ProtocolError> {
        #[cfg(all(test, target_os = "linux"))]
        super::exit_drain_tests::pause_retained_confirmation(self.source.id);
        #[cfg(all(test, target_os = "linux"))]
        if self.upgrade_restart
            && let Some(action) =
                BEFORE_RETAINED_UPGRADE_CONFIRMATION.with(|hook| hook.borrow_mut().take())
        {
            action();
        }
        let deadline = if self.upgrade_restart {
            Instant::now() + OPENING_IN_UPDATE
        } else {
            opening_deadline(host, self.source.id)
        };
        let ready =
            confirm_saved_conversation(&self.handle, &self.expected, true, deadline, || {
                crate::daemon::termination_requested()
                    || host
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .shutting_down()
            });
        self.finish(host, ready)
    }

    pub(super) fn finish_boot(
        &mut self,
        host: &SharedHost,
        ready: Result<(), String>,
    ) -> Result<Session, ProtocolError> {
        let session = ready.and_then(|()| {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            let record = self.record(&state)?;
            saved_conversation_status(&record.handle(), &self.expected, true)
                .ok_or("The provider stopped before its saved conversation was ready")??;
            let session = record.current_session();
            if session.launch.session_id.as_deref() != Some(self.expected.as_str()) {
                return Err(SAVED_CONVERSATION_MISMATCH.into());
            }
            Ok(session)
        });
        let session = self.finish_cleanup(host, session)?;
        drop(self.admission.take());
        super::state::retire_stopped_upgrade_chat(host, session.id);
        if !super::agent_execution::follow_restart(host, &session) {
            adopt_resumed_plain_chat_pane(host, &session);
        }
        Ok(session)
    }

    fn record<'a>(&self, state: &'a HostState) -> Result<&'a Record, String> {
        let record = state
            .chats
            .get(&self.source.id)
            .ok_or("The resumed conversation disappeared")?;
        if record.execution_instance() != self.instance
            || !record.handle().same_attachment(&self.handle)
        {
            return Err("The resumed conversation changed its owner".into());
        }
        Ok(record)
    }

    fn finish(
        &mut self,
        host: &SharedHost,
        ready: Result<(), String>,
    ) -> Result<ServerResponse, ProtocolError> {
        let confirmation = ready.and_then(|()| {
            let session = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                self.record(&state)?.session()
            };
            let current =
                current_session_snapshot(host, session, self.handle.clone(), self.instance)
                    .map_err(|error| error.message)?;
            match &current {
                ServerResponse::ChatAttached { snapshot, .. }
                    if snapshot.ready
                        && !snapshot.exited
                        && snapshot.session_id.as_deref() == Some(self.expected.as_str()) =>
                {
                    Ok(current)
                }
                _ => Err("The provider stopped before its saved conversation was ready".into()),
            }
        });
        self.finish_cleanup(host, confirmation)
    }

    fn finish_cleanup<T>(
        &mut self,
        host: &SharedHost,
        confirmation: Result<T, String>,
    ) -> Result<T, ProtocolError> {
        let message = match confirmation {
            Err(message) if !self.upgrade_restart => message,
            result => {
                // Restore owns cleanup of a rejected replacement. The exact
                // hosted attachment owns the helper once this guard is gone.
                retained_actor::forget_startup(host, &self.source, &self.context);
                if result.is_ok() {
                    pane_start::finish_prepared_resume(host, self.source.id);
                }
                return result.map_err(retryable_unavailable);
            }
        };
        let id = self.source.id;
        #[cfg(test)]
        retained_admission_tests::pause_failed_confirmation(id);
        let target = {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            let record = state.chats.get(&id).ok_or_else(|| {
                unavailable("The unconfirmed conversation lost its cleanup owner")
            })?;
            if record.execution_instance() != self.instance
                || !record.handle().same_attachment(&self.handle)
            {
                // A newly authenticated proxy for this same actor owns
                // cleanup. Release only our obsolete startup reservation.
                let same_actor = record.execution_instance() == self.instance
                    && record.handle().same_actor(&self.handle);
                drop(state);
                if same_actor {
                    retained_actor::forget_startup(host, &self.source, &self.context);
                }
                return Err(unavailable(
                    "The unconfirmed conversation changed its owner",
                ));
            }
            let target = CloseTarget::from_record(record);
            let pending = state
                .native_actor_startups
                .get_mut(&id)
                .filter(|pending| Arc::ptr_eq(&pending.context, &self.context))
                .ok_or_else(|| {
                    unavailable("The unconfirmed conversation lost its startup reservation")
                })?;
            pending.failed_close = Some(target.clone());
            target
        };
        if let Err(cleanup) =
            close_captured_with_startup(host, target, self.admission.take(), false)
        {
            return Err(retryable_unavailable(format!(
                "{message}. The exact startup cleanup owner is retained: {}. Retry finishes its normal close before another launch.",
                cleanup.message
            )));
        }
        retained_actor::forget_startup(host, &self.source, &self.context);
        Err(retryable_unavailable(message))
    }
}

const SAVED_CONVERSATION_MISMATCH: &str =
    "The provider opened a different conversation; the saved conversation is unchanged";

fn saved_conversation_status(
    handle: &Handle,
    expected: &str,
    require_ready: bool,
) -> Option<Result<(), String>> {
    if let Some(failure) = handle.failure() {
        return Some(Err(failure));
    }
    if handle.is_completed() {
        return Some(Err(
            "The provider exited before confirming the saved conversation; it remains unchanged"
                .into(),
        ));
    }
    if let Some(actual) = handle.confirmed_session_id() {
        if actual != expected {
            return Some(Err(
                "The provider opened a different conversation; the saved conversation is unchanged"
                    .into(),
            ));
        }
        if !require_ready || handle.is_ready() {
            return Some(Ok(()));
        }
    }
    None
}

/// How long a provider may take to open a saved conversation. A long one is
/// read whole first, and the actor watches that: it fails a provider that says
/// nothing for a while, and this wait ends with it. So this only has to end
/// before the client that asked stops waiting for the reply; see
/// `CHAT_ATTACH_TIMEOUT` in `chat::client`.
const OPENING_SAVED: Duration = Duration::from_secs(55);
/// The same for the successor of an account switch the daemon makes by itself.
/// One that a client asked for has what is left of `ACCOUNT_SWITCH_LIMIT`.
const OPENING_MOVED: Duration = Duration::from_secs(25);
/// The same while an update restores its conversations one after another. No
/// window can connect meanwhile, and the update counts 30 seconds for each.
const OPENING_IN_UPDATE: Duration = Duration::from_secs(15);

/// Until when to wait for conversation `id` to open, by who waits for it.
fn opening_deadline(host: &SharedHost, id: TerminalId) -> Instant {
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    let original = state
        .account_moves
        .iter()
        .find_map(|(original, moved)| (*moved == id).then_some(original));
    match original {
        Some(original) => state
            .account_move_deadlines
            .get(original)
            .copied()
            .unwrap_or_else(|| Instant::now() + OPENING_MOVED),
        None => Instant::now() + OPENING_SAVED,
    }
}

/// With `require_ready`, confirmation also waits for the provider to answer
/// initialize, for a caller that goes on to require a ready provider.
fn confirm_saved_conversation(
    handle: &Handle,
    expected: &str,
    require_ready: bool,
    deadline: Instant,
    cancelled: impl Fn() -> bool,
) -> Result<(), String> {
    loop {
        if cancelled() {
            return Err(
                "Opening the saved conversation was cancelled; it remains unchanged".into(),
            );
        }
        if let Some(status) = saved_conversation_status(handle, expected, require_ready) {
            return status;
        }
        if Instant::now() >= deadline {
            return Err("The provider did not confirm the exact saved conversation in time; it remains unchanged".into());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

pub(super) fn process(
    host: &SharedHost,
    client: ClientId,
    request: ClientRequest,
) -> Result<ServerResponse, ProtocolError> {
    process_admitted(host, client, request, &mut None)
}

pub(super) fn process_admitted(
    host: &SharedHost,
    client: ClientId,
    request: ClientRequest,
    shared: &mut Option<Shared<'_>>,
) -> Result<ServerResponse, ProtocolError> {
    match begin_admitted(host, client, request, shared)? {
        Begun::Done(response) => Ok(response),
        Begun::Unanswered(unanswered) => unanswered.settle(),
    }
}

/// As [`process_admitted`], but returns a message its provider answers later
/// as soon as the provider has it, with the agent's gate released.
pub(super) fn begin_admitted(
    host: &SharedHost,
    client: ClientId,
    request: ClientRequest,
    shared: &mut Option<Shared<'_>>,
) -> Result<Begun, ProtocolError> {
    let request = match request {
        ClientRequest::ChatCommand { chat_id, command }
        | ClientRequest::ChatDeliver {
            chat_id, command, ..
        } if reads_chat_cache(&command) => {
            // Cache reads leave agent ownership unchanged. They also must not
            // hold an agent's dispatch lock while an exclusive request runs.
            return begin_chat_command(host, client, chat_id, command, None, shared.take());
        }
        request => request,
    };
    begin_claimed(
        host,
        client,
        request,
        |_| Ok(false),
        |request| begin_inner(host, client, request),
    )
}

/// Stops `chat_id` for a person who saw its publication `seen`, and says
/// whether that came late. A Stop for a turn that has ended leaves the later
/// one alone that has started since or is about to, and leaves no mark: that
/// turn was not stopped, its agent keeps its owner, and what follows it still
/// does. Between here and the provider a turn can still end; one the provider
/// then starts is stopped, as by any Stop.
pub(super) fn stop_seen(
    host: &SharedHost,
    client: ClientId,
    chat_id: TerminalId,
    seen: u64,
) -> Result<bool, ProtocolError> {
    let came_late = |next_waiting| {
        let (handle, provider) = host
            .chat_presentation()
            .command_target(client, chat_id, false)?;
        // OMP can report one prompt as several turns, and older versions
        // don't say that they belong together.
        Ok::<_, ProtocolError>(
            provider != Provider::Omp && handle.stop_came_late(seen, next_waiting),
        )
    };
    if came_late(false)? {
        return Ok(true);
    }
    let request = ClientRequest::ChatCommand {
        chat_id,
        command: crate::chat::Command::Interrupt,
    };
    let mut late = false;
    let begun = begin_claimed(
        host,
        client,
        request,
        |next_waiting| {
            late = came_late(next_waiting)?;
            Ok(late)
        },
        |request| begin_inner(host, client, request),
    )?;
    if let Begun::Unanswered(unanswered) = begun {
        unanswered.settle()?;
    }
    Ok(late)
}

/// Refuses `client` unless it has attached the conversation.
pub(super) fn require_attached(
    host: &SharedHost,
    client: ClientId,
    chat_id: TerminalId,
) -> Result<(), ProtocolError> {
    host.chat_presentation()
        .command_target(client, chat_id, false)
        .map(|_| ())
}

/// The conversation, if `client` can stop one task its agent left running.
/// That neither ends a turn nor takes a cagents agent over from its owner,
/// but only the person does it.
pub(super) fn stops_tasks(
    host: &SharedHost,
    client: ClientId,
    chat_id: TerminalId,
) -> Result<Option<Handle>, ProtocolError> {
    use super::agent_execution::terminals;
    if terminals::acting_for(host, client).is_some() {
        return Err(ProtocolError::new(
            ProtocolErrorCode::PermissionDenied,
            terminals::Guardrail::AgentTakeover.refusal(),
            false,
        ));
    }
    let (handle, provider) = host
        .chat_presentation()
        .command_target(client, chat_id, false)?;
    let able = matches!(provider, Provider::Claude | Provider::Codex) && handle.stops_tasks();
    Ok(able.then_some(handle))
}

/// The conversation, if `client` can start another from before one of its
/// messages. It goes on as it was, but only the person does this: the new
/// one is theirs, with the permissions this one has.
pub(super) fn branches_before(
    host: &SharedHost,
    client: ClientId,
    chat_id: TerminalId,
) -> Result<Option<Handle>, ProtocolError> {
    use super::agent_execution::terminals;
    if terminals::acting_for(host, client).is_some() {
        return Err(ProtocolError::new(
            ProtocolErrorCode::PermissionDenied,
            terminals::Guardrail::AgentTakeover.refusal(),
            false,
        ));
    }
    let (handle, provider) = host
        .chat_presentation()
        .command_target(client, chat_id, false)?;
    let able = matches!(provider, Provider::Claude | Provider::Codex) && handle.branches_before();
    Ok(able.then_some(handle))
}

/// Runs `apply` once `request` holds what a person's request to an agent
/// takes, unless `came_late`; see
/// [`interactive_unless`](super::agent_execution::interactive_unless).
fn begin_claimed(
    host: &SharedHost,
    client: ClientId,
    request: ClientRequest,
    came_late: impl FnOnce(bool) -> Result<bool, ProtocolError>,
    apply: impl FnOnce(ClientRequest) -> Result<Begun, ProtocolError>,
) -> Result<Begun, ProtocolError> {
    #[cfg(target_os = "linux")]
    if let ClientRequest::ChatCommand { chat_id, command }
    | ClientRequest::ChatDeliver {
        chat_id, command, ..
    } = &request
        && defer_interactive_claim(host, client, *chat_id, command)
    {
        return apply(request);
    }
    super::agent_execution::interactive_unless(host, client, request, came_late, apply)
}

fn begin_inner(
    host: &SharedHost,
    client: ClientId,
    request: ClientRequest,
) -> Result<Begun, ProtocolError> {
    match request {
        ClientRequest::ChatDeliver {
            chat_id,
            command,
            delivery,
        } => begin_chat_command(host, client, chat_id, command, Some(delivery), None),
        request => process_inner(host, client, request).map(Begun::Done),
    }
}

#[cfg(target_os = "linux")]
fn defer_interactive_claim(
    host: &SharedHost,
    client: ClientId,
    chat: TerminalId,
    command: &crate::chat::Command,
) -> bool {
    if !host.chat_presentation().has_deferred_native() {
        return false;
    }
    let (instance, handle, session) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if !input_has_deferred_authority(&state, client, chat) {
            return false;
        }
        let record = &state.chats[&chat];
        (
            record.execution_instance(),
            record.handle(),
            record.session(),
        )
    };
    let provider = session.launch.provider;
    let claims =
        super::agent_execution::claims_deferred_interaction(host, &handle, provider, command);
    if !claims && !super::agent_execution::allows_more(&handle, command) {
        return true;
    }
    // Read before the command is applied, which can change it.
    let before = super::agent_execution::runs_with_now(host, &session);
    // The normal path claims before sending. This one records that same
    // intention against the exact attachment, without queueing the command.
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    if !input_has_deferred_authority(&state, client, chat)
        || state.workspace_deferred_native.get(&chat) != Some(&instance)
    {
        return false;
    }
    if claims {
        state.workspace_deferred_interaction.insert(chat, instance);
    }
    if state
        .workspace_deferred_use
        .get(&chat)
        .is_none_or(|(noted, _)| *noted != instance)
    {
        state
            .workspace_deferred_use
            .insert(chat, (instance, before));
    }
    true
}

#[cfg(target_os = "linux")]
fn input_has_deferred_authority(state: &HostState, client: ClientId, chat: TerminalId) -> bool {
    client != super::agent_execution::EXECUTION_CLIENT
        && !state.client_standing.is_agent(client)
        && state.chats.get(&chat).is_some_and(|record| {
            state.workspace_deferred_native.get(&chat) == Some(&record.execution_instance())
                && record.has_subscriber(client)
                && record.session().proof.as_ref() == Some(state.proof())
        })
}

pub(super) fn read_presentation(
    host: &SharedHost,
    client: ClientId,
    chat_id: crate::model::TerminalId,
    after_generation: Option<u64>,
    shared: Option<Shared<'_>>,
) -> Result<crate::terminal_ipc::PreparedResponse, ProtocolError> {
    read_window(
        host,
        client,
        chat_id,
        after_generation,
        shared,
        |handle, after| {
            handle
                .presentation_wire(chat_id, after)
                .map(|response| (chat::own_window::Scope::Shared, response))
        },
    )
    .map(|(_, response)| response)
}

/// Reads a visible chat using section-versioned deltas and lazy subagent
/// transcripts, obeying the same attachment, visibility, and sandbox-approval
/// fences as [`read_presentation`].
pub(super) fn read_lean(
    host: &SharedHost,
    client: ClientId,
    ask: &chat::lean::ReadAsk,
) -> Result<chat::lean::ReadReply, ProtocolError> {
    use chat::lean::{self, ReadReply};
    let (handle, provider) = match host
        .chat_presentation()
        .read_handle_with_provider(client, ask.chat_id)
    {
        Some(result) => result?,
        None => {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(receipt) = state.chat_handoffs.get(&ask.chat_id) {
                receipt.require_attached(client)?;
                if !receipt.subscribers.get(&client).copied().unwrap_or(false) {
                    return Err(error(
                        "Hidden chat has no presentation stream; make it visible before reading",
                    ));
                }
                if ask
                    .after_generation
                    .is_some_and(|generation| generation >= receipt.generation)
                {
                    if let Some(focused) = &ask.focused_subagent
                        && !ask.has_focused_items
                    {
                        let snapshot = receipt.snapshot();
                        if let Some(agent) = snapshot.subagents.iter().find(|a| a.id == *focused)
                            && !agent.items.is_empty()
                        {
                            return Ok(ReadReply::Subagent {
                                generation: snapshot.generation,
                                id: agent.id.clone(),
                                items: agent.items.clone(),
                            });
                        }
                    }
                    return Ok(ReadReply::Unchanged);
                }
                let mut snapshot = receipt.snapshot();
                let provider = receipt.source.launch.provider;
                let (summaries, sections, focused_child) =
                    lean::strip_snapshot(provider, &mut snapshot, ask.focused_subagent.as_deref());
                return Ok(ReadReply::Snapshot {
                    snapshot: Box::new(snapshot),
                    subagents: summaries,
                    sections,
                    focused_child,
                });
            }
            let record = attached(&state, client, ask.chat_id)?;
            if !record.stream().is_visible_to(client) {
                return Err(error(
                    "Hidden chat has no presentation stream; make it visible before reading",
                ));
            }
            (record.handle(), record.session().launch.provider)
        }
    };
    let approvals = host.services().sandbox_approvals();
    let plan = approvals.prepare_read(client, ask.chat_id, ask.after_generation);
    let reply = if plan.overlay_gen().is_none()
        && let Some(local_reply) = handle.read_lean_local(provider, ask)
    {
        local_reply
    } else {
        let response = handle
            .presentation_wire(ask.chat_id, plan.actor_after())
            .map_err(read_failure)?;
        let (response, applied) =
            super::sandbox_approvals::SandboxApprovals::apply_to_response(&plan, response);
        let reply = handle
            .convert_lean_response(provider, response, ask)
            .map_err(read_failure)?;
        require_current_read_attachment(
            host,
            client,
            ask.chat_id,
            &handle,
            "Chat attachment changed while preparing its transcript",
        )?;
        if applied && let Some(overlay_gen) = plan.overlay_gen() {
            approvals.record_served(client, ask.chat_id, overlay_gen);
        }
        return Ok(reply);
    };
    require_current_read_attachment(
        host,
        client,
        ask.chat_id,
        &handle,
        "Chat attachment changed while preparing its transcript",
    )?;
    Ok(reply)
}

pub(super) fn seed_lean_cache(
    host: &SharedHost,
    chat_id: TerminalId,
    snapshot: &chat::Snapshot,
    summaries: Vec<(chat::lean::SubagentSummary, Option<String>, Option<String>)>,
) {
    let handle = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .get(&chat_id)
        .map(|record| record.handle());
    if let Some(handle) = handle {
        let order = snapshot.items.iter().map(|item| item.id.clone()).collect();
        handle.seed_lean_cache(snapshot.generation, order, summaries);
    }
}

/// What `client` wants to be shown of a chat it has attached and shown.
pub(super) fn own_window(
    host: &SharedHost,
    client: ClientId,
    ask: &chat::own_window::Ask,
) -> Result<chat::own_window::Reply, ProtocolError> {
    let (scope, response) =
        read_window(host, client, ask.chat, ask.after, None, |handle, after| {
            handle.own_window(&chat::own_window::Ask {
                after,
                ..ask.clone()
            })
        })?;
    let response = match response {
        crate::terminal_ipc::PreparedResponse::EncodedChat { bytes, .. } => bytes,
        crate::terminal_ipc::PreparedResponse::Decoded(response) => postcard::to_stdvec(&response)
            .map_err(|error| {
                ProtocolError::new(ProtocolErrorCode::Internal, error.to_string(), false)
            })?,
    };
    Ok(chat::own_window::Reply { scope, response })
}

/// Reads a window of a chat that `client` has attached and shown, with
/// `read`, which is given the generation a change may be based on. A chat
/// between two processes has the one window its receipt keeps, as one that
/// ended does.
fn read_window(
    host: &SharedHost,
    client: ClientId,
    chat_id: crate::model::TerminalId,
    after_generation: Option<u64>,
    shared: Option<Shared<'_>>,
    read: impl FnOnce(
        &Handle,
        Option<u64>,
    ) -> Result<
        (
            chat::own_window::Scope,
            crate::terminal_ipc::PreparedResponse,
        ),
        chat::runtime::ReadFailure,
    >,
) -> Result<
    (
        chat::own_window::Scope,
        crate::terminal_ipc::PreparedResponse,
    ),
    ProtocolError,
> {
    let handle = match host.chat_presentation().read_handle(client, chat_id) {
        Some(result) => result?,
        None => {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(receipt) = state.chat_handoffs.get(&chat_id) {
                receipt.require_attached(client)?;
                if !receipt.subscribers.get(&client).copied().unwrap_or(false) {
                    return Err(error(
                        "Hidden chat has no presentation stream; make it visible before reading",
                    ));
                }
                let response = ServerResponse::ChatSnapshot {
                    chat_id,
                    snapshot: after_generation
                        .is_none_or(|generation| generation < receipt.generation)
                        .then(|| receipt.snapshot()),
                };
                return Ok((chat::own_window::Scope::Ended, response.into()));
            }
            let record = attached(&state, client, chat_id)?;
            if !record.stream().is_visible_to(client) {
                return Err(error(
                    "Hidden chat has no presentation stream; make it visible before reading",
                ));
            }
            record.handle()
        }
    };
    // Presentation reads leave daemon custody unchanged. A slow retained
    // reply must let shutdown and upgrade take exclusive admission.
    drop(shared);
    let approvals = host.services().sandbox_approvals();
    let plan = approvals.prepare_read(client, chat_id, after_generation);
    // The owner asks for another read after a failure it may recover from;
    // until then the reader shows the failure.
    let (scope, response) = read(&handle, plan.actor_after()).map_err(read_failure)?;
    let (response, applied) =
        super::sandbox_approvals::SandboxApprovals::apply_to_response(&plan, response);
    // A close, detach, replacement actor, or visibility change during
    // hydration must not publish data under the old attachment.
    require_current_read_attachment(
        host,
        client,
        chat_id,
        &handle,
        "Chat attachment changed while preparing its transcript",
    )?;
    if applied && let Some(overlay_gen) = plan.overlay_gen() {
        approvals.record_served(client, chat_id, overlay_gen);
    }
    Ok((scope, response))
}

/// Borrow the complete native transition only while its closing reservation is
/// alive. Ordinary terminal spawns cannot bypass native admission with an ID.
pub(super) struct TerminalViewReservation<'a> {
    kind: TerminalViewKind<'a>,
}

enum TerminalViewKind<'a> {
    Codex {
        owners: &'a paired_close::Owners,
        closing: &'a capacity::Reservation,
    },
    /// Only retained-actor recovery constructs this after authenticating the
    /// helper and committing its exact console replacement intent.
    RetainedConsole { requested: &'a Session },
}

impl TerminalViewReservation<'_> {
    pub(super) fn retained_console(requested: &Session) -> TerminalViewReservation<'_> {
        TerminalViewReservation {
            kind: TerminalViewKind::RetainedConsole { requested },
        }
    }

    /// Whether this starts the console a retained agent is owed under `id`.
    pub(super) fn replaces_console(&self, id: TerminalId) -> bool {
        matches!(&self.kind, TerminalViewKind::RetainedConsole { requested } if requested.id == id)
    }

    pub(super) fn authorizes(&self, state: &HostState, terminal_id: TerminalId) -> bool {
        match &self.kind {
            TerminalViewKind::Codex { owners, closing } => {
                owners.target.source.id == terminal_id
                    && owners.require_locked(state, closing).is_ok()
                    && state.chats.get(&terminal_id).is_some_and(|record| {
                        record.returning_terminal()
                            && record.session().launch.provider == Provider::Codex
                            && record.session().terminal.is_none()
                            && record.paired_terminal.is_none()
                    })
            }
            TerminalViewKind::RetainedConsole { requested } => {
                requested.id == terminal_id
                    && state.chat_spawning.get(&terminal_id) == Some(*requested)
                    && !state.chats.contains_key(&terminal_id)
                    && !state.native_closing.contains_key(&terminal_id)
                    && !state.chat_handoffs.contains_key(&terminal_id)
            }
        }
    }
}

/// A close capability captures one hosted attachment, not just its reusable ID.
/// Execution callers authenticate their model origin before obtaining it; UI
/// callers must pass the ordinary subscriber admission above.
#[derive(Clone)]
pub(super) struct CloseTarget {
    source: Session,
    handle: Handle,
    instance: uuid::Uuid,
    only_subscriber: Option<ClientId>,
}

impl CloseTarget {
    /// Who closes the chat, which a turn the close stops says; see
    /// [`Handle::decide_close_cause`].
    pub(super) fn decide_close_cause(&self, by: chat::StopCause) {
        self.handle.decide_close_cause(by);
    }

    fn capture(state: &HostState, record: &Record) -> Result<Self, ProtocolError> {
        if state.shutting_down() || state.chat_handoffs.contains_key(&record.session().id) {
            return Err(unavailable(
                "Native ownership is shutting down or returning to terminal",
            ));
        }
        if record.handle().is_close_only() {
            return Err(unavailable(
                "This exact retained actor is reserved for cleanup",
            ));
        }
        Ok(Self::from_record(record))
    }

    fn from_record(record: &Record) -> Self {
        Self {
            source: record.session(),
            handle: record.handle(),
            instance: record.execution_instance(),
            only_subscriber: None,
        }
    }

    pub(super) fn for_execution(
        state: &HostState,
        record: &Record,
        expected: &Session,
    ) -> Result<Self, ProtocolError> {
        if !crate::agent_execution::same_chat_process(&record.session(), expected) {
            return Err(unavailable(
                "The agent ownership changed before close; its successor was not stopped",
            ));
        }
        Self::capture(state, record)
    }

    pub(super) fn recover_for_close(
        host: &SharedHost,
        session: &Session,
        instance: uuid::Uuid,
    ) -> Result<Self, ProtocolError> {
        retained_actor::recover_cleanup_attachment_for_start(host, session).map_err(setup_error)?;
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state
            .chats
            .get(&session.id)
            .filter(|record| record.execution_instance() == instance)
            .ok_or_else(|| unavailable("The conversation's cleanup owner changed"))?;
        Self::for_execution(&state, record, session)
    }

    fn replaces_completed(&self, record: &Record) -> bool {
        record.handle().is_completed()
            && record.handle().actor_identity().is_none()
            && !record.handle().is_read_only_history()
            && self.matches(record)
    }

    fn matches(&self, record: &Record) -> bool {
        record.session() == self.source
            && record.execution_instance() == self.instance
            && record.handle().same_attachment(&self.handle)
            && self.only_subscriber.is_none_or(|client| {
                record
                    .stream()
                    .subscribers
                    .keys()
                    .all(|owner| *owner == client)
            })
    }

    fn require_current(&self, host: &SharedHost) -> Result<(), ProtocolError> {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down()
            || state.chat_handoffs.contains_key(&self.source.id)
            || !state
                .chats
                .get(&self.source.id)
                .is_some_and(|record| self.matches(record))
        {
            return Err(unavailable(
                "The thread changed while its previous actor was closing.",
            ));
        }
        Ok(())
    }
}

/// Closes what a completed local worker of an automation still owns, and
/// proves that nothing else has its conversation.
fn close_completed_owner(
    host: &SharedHost,
    handle: &Handle,
    source: &Session,
) -> Result<(), String> {
    handle.decide_detached_work(super::agent_execution::detached_work_on_close(
        host, source.id,
    ));
    handle.close_for_resume()?;
    if has_native_owner(source).map_err(|error| error.message)? {
        return Err("The automation's native owner has not confirmed its stop".into());
    }
    Ok(())
}

/// Proves that nothing runs any more of an automation's conversation whose
/// provider exited by itself in the middle of a run. The conversation stays to
/// be opened again for the next run. An error leaves its owner in place.
pub(super) fn settle_exited_automation(
    host: &SharedHost,
    source: &Session,
    handle: &Handle,
) -> Result<(), String> {
    let hosted = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .chats
            .get(&source.id)
            .filter(|record| record.handle().same_attachment(handle))
            .map(Record::session)
            .ok_or("The exact automation provider changed before settlement")?
    };
    // A helper publishes how its provider ended only once it is closed.
    if retained_actor::finish_exited_attachment_for_start(host, &hosted)
        .map_err(|error| error.to_string())?
    {
        return Ok(());
    }
    if handle.actor_identity().is_some() || !handle.is_completed() {
        return Err("The automation provider has not confirmed its stop".into());
    }
    close_completed_owner(host, handle, &hosted)
}

/// The page kept of a conversation whose close is proved: its newest messages,
/// wherever its readers left the window they share. A helper that did not
/// publish those as it ended, being older or for want of room, leaves only
/// that window. It is kept then, and its `has_later` says what it lacks.
/// Both are read from what the close left here, so no helper is waited for.
fn ended_page(handle: &Handle) -> Option<chat::Snapshot> {
    let shown = handle.snapshot(None)?;
    if shown.has_later
        && let Ok(newest) = handle.newest()
    {
        return Some(newest);
    }
    Some(shown)
}
/// A settled fresh run keeps its stopped conversation for the workspace or run
/// history. Its provider and optional console no longer occupy runtime slots.
pub(super) fn settle_fresh_automation(
    host: &SharedHost,
    agent: &crate::agent_execution::Agent,
    run: crate::model::RunId,
    source: &Session,
    handle: &Handle,
) -> Result<(), String> {
    use crate::model::{TerminalContinuity, TerminalExit};
    let (target, paired, fence) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state
            .chats
            .get(&source.id)
            .filter(|record| record.handle().same_attachment(handle))
            .ok_or("The exact automation provider changed before settlement")?;
        let target =
            CloseTarget::for_execution(&state, record, source).map_err(|error| error.message)?;
        let paired = match (
            &record.paired_terminal,
            &agent.console,
            state.terminals.get(&source.id),
        ) {
            (None, _, None) => None,
            (Some(worker), Some(issued), Some(current))
                if worker.same_worker(&current.handle)
                    && matches_paired_terminal(&current.session, issued, state.proof()) =>
            {
                Some((issued.clone(), worker.clone(), state.proof().clone()))
            }
            _ => return Err("The exact automation console changed before settlement".into()),
        };
        let fence = capacity::Reservation::closing(host, &mut state, &target.source)
            .map_err(|error| error.message)?;
        (target, paired, fence)
    };
    if !handle.is_completed() {
        return Err("The automation provider has not confirmed its stop".into());
    }
    if handle.awaits_close() {
        // Its provider exited by itself. Only a close makes the helper publish
        // the conversation's end, which its retirement and the transcript
        // below are read from.
        handle.decide_detached_work(super::agent_execution::detached_work_on_close(
            host, source.id,
        ));
        handle.close_for_resume()?;
    }
    if handle.actor_identity().is_none() {
        // A completed local worker can still own a detached Codex app-server
        // after transport loss. Join and close its exact owner as ChatClose
        // does before publishing a stop or releasing capacity.
        close_completed_owner(host, handle, &target.source)?;
        let _ = return_listener_allocation(&target.source);
    }
    super::agent_execution::flush_observations(host, source.id, target.instance)?;
    let current = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .chats
            .get(&source.id)
            .filter(|record| target.matches(record) && fence.holds(&state, source.id))
            .map(Record::current_session)
            .ok_or("The automation provider changed before its final input could be saved")?
    };
    archive_completed_queue(host, &target.source, current, target.instance, handle)
        .map_err(|error| error.message)?;
    if let Some((terminal, worker, proof)) = &paired {
        if worker.holder_identity().is_some() {
            worker.close_with_receipt(terminal, proof)?;
        } else {
            worker.shutdown().map_err(|error| error.to_string())?;
        }
    }
    // A retained reducer commits its bounded automation transcript strictly
    // before proved retirement releases the helper and provider. Local handles
    // have no helper to retire and save their stopped transcript right below.
    retained_actor::finish_close_for_automation(host, handle, &target.source, run)?;
    if handle.actor_identity().is_none()
        && agent.spec.surface == crate::agent_execution::Surface::Chat
        && !source.launch.provider.keeps_history_by_session_id()
    {
        let snapshot =
            ended_page(handle).ok_or("The automation's stopped transcript is unavailable")?;
        let registry = super::agent_execution::registry(host)?;
        let current = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent(agent.id)?;
        let Some(crate::agent_execution::HostedSession::Chat(bound)) = current.session else {
            return Err("The automation changed before its transcript was saved".into());
        };
        if !crate::agent_execution::same_chat_process(&bound, source) {
            return Err("The automation changed before its transcript was saved".into());
        }
        let saved = floor_history::bounded_automation_transcript(&bound, snapshot)?;
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .save_automation_transcript(run, agent.id, &saved)?;
    }
    super::agent_execution::stopped(host, &target.source)?;
    let Some((terminal, worker, _)) = paired else {
        return host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .mark_automation_chat_stopped(source.id, target.instance);
    };
    let exit = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if !fence.holds(&state, source.id)
            || !state
                .terminals
                .get(&terminal.id)
                .is_some_and(|record| worker.same_worker(&record.handle))
        {
            return Err(
                "The paired terminal changed before its final output could be saved".into(),
            );
        }
        match state
            .descriptor(super::agent_execution::EXECUTION_CLIENT, terminal.id)
            .map_err(|error| error.message)?
            .session
            .continuity
        {
            TerminalContinuity::RelaunchAvailable {
                last_exit: Some(exit),
                ..
            } => exit,
            _ => TerminalExit {
                code: None,
                signal: None,
                occurred_at_unix_ms: super::agent_execution::now().try_into().unwrap_or(i64::MAX),
            },
        }
    };
    let registry = super::agent_execution::registry(host)?;
    let changed = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .finish_automation_console(agent, &terminal, exit)?;
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    if !fence.holds(&state, source.id)
        || !state
            .terminals
            .get(&terminal.id)
            .is_some_and(|record| worker.same_worker(&record.handle))
    {
        return Err(
            "The paired terminal changed during settlement; its replacement was retained".into(),
        );
    }
    state.retire_terminal(terminal.id);
    if let Some(record) = state.chats.get_mut(&source.id) {
        record.paired_terminal = None;
    }
    state.mark_automation_chat_stopped(source.id, target.instance)?;
    drop(state);
    if changed {
        super::agent_execution::announce(host, &registry);
    }
    Ok(())
}

/// Release attachments for stopped fresh runs that have no workspace pane.
/// Keep their execution receipts and transcripts for an explicit Open.
pub(super) fn detach_stopped_automation_chats(
    host: &SharedHost,
    sources: &[Session],
) -> Vec<Record> {
    if sources.is_empty() {
        return Vec::new();
    }
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    sources
        .iter()
        .filter_map(|source| {
            let record = state.chats.get(&source.id)?;
            if (state.automation_chat_stopped(record)
                && crate::agent_execution::same_chat_process(&record.session(), source))
                || (record.handle().is_read_only_history()
                    && record.session().is_saved_history_projection_of(source))
            {
                remove_closed_chat(&mut state, source.id)
            } else {
                None
            }
        })
        .collect()
}

#[must_use = "drop the record only after unlocking the host"]
fn remove_closed_chat(state: &mut HostState, chat_id: TerminalId) -> Option<Record> {
    state.inventory_changed();
    let record = state.remove_chat(chat_id);
    if let Some(notifications) = state.services.notifications() {
        notifications.retire(chat_id);
    }
    record
}

pub(super) fn close_captured(
    host: &SharedHost,
    target: CloseTarget,
) -> Result<ServerResponse, ProtocolError> {
    close_captured_with_startup(host, target, None, false)
}

/// As [`close_captured`], on the word of someone who wants the chat gone. An
/// agent that is at work there doesn't go on in a daemon that starts before
/// this has closed it, as its provider can end long before.
pub(super) fn close_for_good(
    host: &SharedHost,
    target: CloseTarget,
) -> Result<ServerResponse, ProtocolError> {
    close_captured_with_startup(host, target, None, true)
}

fn close_captured_with_startup(
    host: &SharedHost,
    target: CloseTarget,
    mut startup: Option<capacity::Reservation>,
    for_good: bool,
) -> Result<ServerResponse, ProtocolError> {
    let chat_id = target.source.id;
    let handle = target.handle.clone();
    let source = target.source.clone();
    let (closing, current) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = state
            .chats
            .get(&chat_id)
            .filter(|record| target.matches(record))
        else {
            return Err(unavailable(
                "The exact native attachment changed before close",
            ));
        };
        let current = record.current_session();
        if startup
            .as_ref()
            .is_some_and(|reservation| !reservation.holds(&state, chat_id))
        {
            return Err(unavailable("The failed start lost its exact reservation"));
        }
        let closing = match startup.take() {
            Some(startup) => startup,
            None => capacity::Reservation::removing(host, &mut state, &source, current.clone())?,
        };
        (closing, current)
    };
    super::agent_execution::preflight_retirement(host, &source).map_err(unavailable)?;
    target.require_current(host)?;
    let local_startup =
        retained_actor::prove_local_startup_closed(host, &source, &current).map_err(unavailable)?;
    let detached = super::agent_execution::detached_work_on_close(host, source.id);
    handle.decide_detached_work(detached);
    // Before its provider ends, or a daemon lost meanwhile would leave it to the
    // next one as cut off.
    super::unfinished::closing(host, chat_id, true);
    if for_good {
        super::unfinished::ask_agent_to_stop(host, chat_id, true);
    }
    // Only a provider that stays takes this back: past its end, whatever else
    // of the close fails, there is nothing to go on.
    if let Err(error) = handle.close_for_resume() {
        super::unfinished::closing(host, chat_id, false);
        if for_good {
            super::unfinished::ask_agent_to_stop(host, chat_id, false);
        }
        // Its Release failed. When that is because the helper died while the
        // provider runs on, say what holds the conversation; the pane offers
        // to end it.
        let refusal = registered_holder_lost_refusal(host, &source);
        #[cfg(target_os = "linux")]
        let refusal = refusal.ok().flatten();
        #[cfg(target_os = "macos")]
        let refusal = refusal.unwrap_or_else(Some);
        return Err(unavailable(refusal.unwrap_or(error)));
    }
    let snapshot = ended_page(&handle).ok_or_else(|| {
        unavailable("Exact native final snapshot is unavailable; retirement remains unconfirmed")
    })?;
    target.require_current(host)?;
    super::agent_execution::flush_observations(host, chat_id, target.instance)
        .map_err(retryable_unavailable)?;
    let (current, retained, pending_cleanup, registered_codex_pair) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state
            .chats
            .get(&chat_id)
            .filter(|record| target.matches(record) && closing.holds(&state, chat_id))
            .ok_or_else(|| {
                unavailable("The thread changed while its previous actor was closing.")
            })?;
        // The holder's paired source includes the provider-confirmed continuity
        // issued before close. The attachment's launch descriptor may predate
        // that confirmation, so it cannot identify the paired receipt.
        #[cfg(target_os = "macos")]
        let issued_pair = state
            .chat_close_reservations
            .get(&chat_id)
            .filter(|removal| {
                removal.source == record.session()
                    && removal.current.launch.provider == Provider::Codex
                    && removal.current.terminal.is_some()
                    && matches!(
                        removal.current.native_continuity,
                        chat::NativeContinuity::Durable { .. }
                    )
                    && record
                        .paired_terminal
                        .as_ref()
                        .is_some_and(|pair| pair.holder_identity().is_some())
            });
        #[cfg(target_os = "linux")]
        let issued_pair: Option<&capacity::CloseRemoval> = None;
        let pending = state.native_closing.get(&chat_id);
        let retained = issued_pair.map_or_else(
            || record.session(),
            |removal| {
                // A previous retained-close request may already have matched and
                // reserved the hosted launch descriptor. Settle that same retry.
                pending
                    .map(native_cleanup::NativeClose::source)
                    .filter(|source| **source == removal.source)
                    .unwrap_or(&removal.current)
                    .clone()
            },
        );
        (
            record.current_session(),
            retained,
            pending.is_some(),
            issued_pair.is_some(),
        )
    };
    // This close may itself have joined a provider that was still running
    // at admission. Only the completed handle can prove its final held input.
    archive_completed_queue(host, &source, current, target.instance, &handle)?;
    if handle.actor_identity().is_some() || registered_codex_pair {
        // The actor's final transcript is available, but its paired console
        // still needs an authenticated terminal cleanup receipt. Keep helper
        // discovery and exact close authority until both owners are proved
        // closed and their semantic retirement has committed.
        native_cleanup::close_captured(host, &retained, &target, &closing, detached)
            .map_err(unavailable)?;
        return Ok(ServerResponse::ChatClosed { chat_id, snapshot });
    }
    let closed_receipt = if !pending_cleanup
        && matches!(
            retained.native_continuity,
            chat::NativeContinuity::Durable { .. }
        ) {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        #[cfg(target_os = "macos")]
        let receipt = if detached == crate::daemon::owned_children::DetachedWork::Stop {
            chat::native_holder::closed_source_for_stop(&retained, state.proof())
        } else {
            chat::native_holder::closed_source(&retained, state.proof())
        };
        #[cfg(target_os = "linux")]
        let receipt = chat::native_holder::closed_source(&retained, state.proof());
        receipt.map_err(unavailable)?.is_some()
    } else {
        false
    };
    if pending_cleanup || closed_receipt || has_native_owner(&retained)? {
        // Closing an exited attachment proves only that local actor is
        // gone. A server preserved by an earlier failed adoption must
        // also acknowledge exact cleanup before this close can succeed.
        target.require_current(host)?;
        native_cleanup::close_captured(host, &retained, &target, &closing, detached)
            .map_err(unavailable)?;
        return Ok(ServerResponse::ChatClosed { chat_id, snapshot });
    }
    let terminal = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state
            .chats
            .get(&chat_id)
            .filter(|record| target.matches(record));
        let paired = record
            .and_then(|record| record.session().terminal)
            .filter(|terminal| terminal.id == chat_id);
        match paired.as_deref().and_then(|source| {
            state
                .terminals
                .get(&source.id)
                .map(|record| (source, record))
        }) {
            Some((source, record))
                if matches_paired_terminal(&record.session, source, state.proof())
                    && state.chats[&chat_id]
                        .paired_terminal
                        .as_ref()
                        .is_some_and(|expected| record.handle.same_worker(expected)) =>
            {
                Some((record.session.clone(), record.handle.clone()))
            }
            Some(_) => {
                return Err(unavailable(
                    "The paired terminal descriptor changed; its replacement was not stopped.",
                ));
            }
            None => None,
        }
    };
    // A console is part of the owned execution. Retain both records
    // until its shutdown is proved, so a failed close remains retryable.
    target.require_current(host)?;
    if let Some((_, terminal)) = &terminal {
        terminal
            .shutdown()
            .map_err(|error| unavailable(error.to_string()))?;
    }
    let record = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if !closing.holds(&state, chat_id)
            || !state
                .chats
                .get(&chat_id)
                .is_some_and(|record| target.matches(record))
        {
            return Err(unavailable(
                "The thread changed while its previous actor was closing.",
            ));
        }
        if let Some((source, handle)) = &terminal
            && state.terminals.get(&source.id).is_none_or(|record| {
                !matches_paired_terminal(&record.session, source, state.proof())
                    || !record.handle.same_worker(handle)
            })
        {
            return Err(unavailable(
                "The paired terminal changed while its previous worker was closing.",
            ));
        }
        let record = remove_closed_chat(&mut state, chat_id);
        if let Some((source, _)) = terminal {
            state.retire_terminal(source.id);
        }
        record
    };
    if let Some(record) = &record {
        // A holder that died before its Release left the allocation behind.
        let _ = return_listener_allocation(&record.session());
        super::agent_execution::retired(host, &record.session()).map_err(unavailable)?;
    }
    drop(record);
    if let Some(retained_actor::ClosedStartup { startup, .. }) = local_startup {
        retained_actor::forget_startup(host, &startup.source, &startup.context);
    }
    super::state::retire_recovered_upgrade_chat(host, chat_id);
    Ok(ServerResponse::ChatClosed { chat_id, snapshot })
}

/// Whether inventory lists `record`'s chat, apart from any reservation that
/// fences it.
pub(super) fn lists_chat_record(state: &HostState, record: &Record) -> bool {
    record.handle().owns_work()
        || record.returning_terminal()
        || state
            .native_actor_startups
            .get(&record.session().id)
            .is_some_and(|pending| {
                pending
                    .failed_close
                    .as_ref()
                    .is_some_and(|target| target.matches(record))
            })
}

pub(super) fn chat_list_inventory(state: &HostState) -> Vec<Session> {
    let mut sessions = state
        .chats
        .values()
        .filter(|record| lists_chat_record(state, record))
        .map(Record::current_session)
        .collect::<Vec<_>>();
    sessions.extend(
        state
            .chat_spawning
            .all()
            .filter(|pending| {
                state.historical_chat_retirements.get(&pending.id) != Some(*pending)
                    && !state.chat_releases.contains(&pending.id)
            })
            .map(|pending| {
                let mut session = pending.clone();
                // Inventory describes this daemon's pending attachment. Keep
                // the reservation's exact caller token unchanged for its CAS.
                session.proof = Some(state.proof().clone());
                session
            }),
    );
    sessions
}

#[cfg(test)]
pub(in crate::host) mod tests;
