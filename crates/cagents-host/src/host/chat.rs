use super::{
    control_gate::Shared,
    lock::HostGuard,
    state::{ClientId, HostLock, HostState, SharedHost},
};
#[cfg(test)]
mod account_isolation_tests;
#[cfg(test)]
mod account_recovery_target_tests;
pub(super) mod background_close;
pub(super) mod capacity;
pub(super) use capacity::open_saved_history;
mod codex_owners;
pub(super) mod codex_reconnect;
mod console_relaunch;
mod stopped_login;
pub(super) use console_relaunch::matched_cli;
#[cfg(test)]
mod console_relaunch_tests;
#[cfg(test)]
mod failed_upgrade_stop_tests;
pub(super) mod floor_history;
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
    Roots as CodexListenerRoots, keep_legacy_listeners_fresh as keep_legacy_codex_listeners_fresh,
};
pub(super) mod inventory;
mod paired_close;
pub(in crate::host) mod pane_start;
pub(super) mod queue_transfer;
pub(super) mod retained_actor;
#[cfg(test)]
mod retained_actor_tests;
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
mod retained_resolution_tests;
mod retained_resume;
#[cfg(test)]
mod start_retryability_tests;
#[cfg(test)]
mod startup_tests;
#[cfg(test)]
mod transcript_retention_tests;
#[cfg(test)]
mod unserved_resume_tests;
pub(super) mod upgrade_resolution;
use super::delivery::{Outbound, publish};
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
pub(super) use native_recovery::AdoptionFailures;
#[cfg(target_os = "linux")]
pub(in crate::host) use native_recovery::reconcile_reopened_authority;
pub(super) use native_recovery::restore_orphaned_native;
pub(super) use native_recovery::restore_orphaned_native_preserving;
use std::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    thread,
    time::{Duration, Instant},
};

pub(super) struct Record {
    pub(super) execution_instance: uuid::Uuid,
    pub(super) console_recipe: Option<crate::model::LaunchRecipe>,
    pub(super) paired_terminal: Option<crate::terminal::TerminalHandle>,
    pub session: Session,
    pub handle: Handle,
    // Retain the exact CLI/account that authorized a shared Codex attachment.
    pub(super) source_process: Option<crate::model::agent_recovery::AgentProcess>,
    pub subscribers: BTreeMap<ClientId, bool>,
    pub(super) observations: BTreeMap<ClientId, Observation>,
    pub completion_observed: bool,
    // A failed terminal spawn must keep the closed actor's execution context
    // retryable and must not disappear through recovery or daemon upgrade.
    pub(super) returning_terminal: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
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
    if state.shutting_down
        || state.startup_state() != crate::terminal_ipc::StartupState::Ready
        || state.transcript_handoffs != 0
    {
        return None;
    }
    let mut roster = chat::protocol::HostedTranscriptSessions::default();
    for record in state.chats.values() {
        let launch = &record.session.launch;
        if matches!(launch.provider, Provider::Claude | Provider::Antigravity) {
            // A history page can own the actor snapshot while we own the host
            // roster. Defer collection so ordinary host requests can proceed.
            let current = record.handle.try_session_id()?;
            if launch.provider == Provider::Antigravity {
                roster.include_antigravity(
                    launch.session_id.as_deref(),
                    current.as_deref(),
                    record.handle.antigravity_transcript_home(),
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
        .values()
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
        self.handle.provider_running()
    }

    pub(super) fn unsubscribed_history(&self) -> bool {
        self.handle.is_read_only_history() && self.subscribers.is_empty()
    }

    fn subscribe(&mut self, client: ClientId) -> (Session, Handle, uuid::Uuid) {
        if let std::collections::btree_map::Entry::Vacant(entry) = self.subscribers.entry(client) {
            entry.insert(false);
            self.observations.insert(
                client,
                Observation {
                    after_generation: self.handle.observe_next_update(),
                    ..Observation::default()
                },
            );
        }
        (
            self.session.clone(),
            self.handle.clone(),
            self.execution_instance,
        )
    }

    /// Only the last visible subscriber leaving changes the actor's visibility.
    pub(super) fn detach(&mut self, client: ClientId) -> bool {
        self.observations.remove(&client);
        let removed = self.subscribers.remove(&client);
        if removed == Some(true) && !self.subscribers.values().any(|visible| *visible) {
            self.handle.set_visible(false);
        }
        removed.is_some() && self.unsubscribed_history()
    }

    /// The conversation as its actor now holds it: the source it started
    /// from, with the provider conversation ID and continuity the actor has
    /// learned since. A new conversation learns its ID only after it starts,
    /// so `session` alone may name none.
    pub(in crate::host) fn current_session(&self) -> Session {
        let mut session = self.session.clone();
        session.launch.session_id = self.handle.session_id();
        session.native_continuity = self.handle.native_continuity();
        session
    }

    /// `source` as its provider has named it since: this conversation's
    /// current session when `source` is the one it started from. Any other
    /// source, such as an alias an upgrade left, names an older identity
    /// and keeps its own.
    pub(in crate::host) fn names(&self, source: &Session) -> Session {
        if self.session == *source {
            self.current_session()
        } else {
            source.clone()
        }
    }

    /// The private recipe is installed only by the execution service after
    /// accepting this actor. A CLI basename or user-supplied argv is no proof.
    pub(super) fn owns_execution_console(&self) -> bool {
        self.session
            .terminal
            .as_ref()
            .is_some_and(|terminal| self.accepts_execution_console(terminal))
    }

    pub(super) fn accepts_execution_console(
        &self,
        terminal: &crate::model::TerminalSession,
    ) -> bool {
        terminal.id == self.session.id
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
    let handle = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        validate_proof(Some(&source), state.proof())?;
        state
            .terminals
            .get(&session.id)
            .filter(|record| !record.handle.is_completed())
            .ok_or_else(|| unavailable("The source terminal is no longer running"))?
            .handle
            .clone()
    };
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
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    validate_proof(Some(&source), state.proof())?;
    state
        .chat_bindings
        .retain(|_, binding| binding.expires > Instant::now());
    if state.chat_bindings.len() >= 128 && !state.chat_bindings.contains_key(&session.id) {
        return Err(unavailable(
            "Too many pending conversation selections; retry after they expire",
        ));
    }
    state.chat_bindings.insert(
        session.id,
        PendingBinding {
            preview: preview.clone(),
            process,
            expires: Instant::now() + Duration::from_secs(120),
        },
    );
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
    let handle = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        validate_proof(Some(&source), state.proof())?;
        state
            .terminals
            .get(&session.id)
            .filter(|record| !record.handle.is_completed())
            .ok_or_else(|| unavailable("The source terminal is no longer running"))?
            .handle
            .clone()
    };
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

#[derive(Default)]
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
    let record = state.chats.get(&id).ok_or_else(|| {
        unavailable("Exact native chat is not hosted; explicit recovery is required")
    })?;
    if record.handle.is_close_only() {
        return Err(unavailable(
            "This exact retained actor is reserved for cleanup",
        ));
    }
    if !record.subscribers.contains_key(&client) {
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
    let record = state.chats.get_mut(&id).ok_or_else(|| {
        unavailable("Exact native chat is not hosted; explicit recovery is required")
    })?;
    if record.handle.is_close_only() {
        return Err(unavailable(
            "This exact retained actor is reserved for cleanup",
        ));
    }
    if !record.subscribers.contains_key(&client) {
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
    ) {
        // Scheduled outcomes belong to the accepted run, not its temporary
        // provider process. The scheduler publishes committed run evidence.
        // Read outside HostState; a failed ownership read cannot safely turn
        // that evidence into a second, session-scoped notification.
        if let Ok(registry) = super::agent_execution::registry(&host) {
            #[cfg(test)]
            ATTENTION_REGISTRY_REACHED.with(|signal| {
                if let Some(signal) = signal.borrow_mut().take() {
                    let _ = signal.send(());
                }
            });
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let automation_owns_attention = registry.agent_for_session(id).and_then(|agent| {
                match agent {
                    Some(agent) => Ok(matches!(
                        agent.origin,
                        crate::agent_execution::Origin::Automation { .. }
                    )),
                    // An observation can arrive just after the saved run
                    // moves to history. Its attention is still run-scoped.
                    None => registry.archived_automation_session(id),
                }
            });
            match automation_owns_attention {
                Ok(true) => return,
                Err(error) => {
                    tracing::warn!(%error, "cannot resolve native attention ownership");
                    return;
                }
                Ok(false) => {}
            }
        }
    }
    let predecessors = if matches!(update, Update::TurnStarted { .. }) {
        super::notifications::predecessor_sessions(&host, id).unwrap_or_else(|error| {
            tracing::debug!(%error, session = %id, "could not resolve attention lineage");
            Default::default()
        })
    } else {
        Default::default()
    };
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    // Validate the producer under the same lock that publishes its update.
    // A retired callback must never target a replacement sharing this pane ID.
    if instance.is_some_and(|instance| {
        state
            .chats
            .get(&id)
            .is_none_or(|record| record.execution_instance != instance)
    }) {
        return;
    }
    if matches!(update, Update::RecordChanged) {
        if let Some(work) = &state.work {
            work.input_changed(id);
        }
        return;
    }
    if matches!(update, Update::TurnStarted { .. }) {
        if state.chats.contains_key(&id)
            && let Some(notifications) = &state.notifications
        {
            notifications.session_started_turn(id, predecessors);
        }
        return;
    }
    if matches!(update, Update::Activity { .. }) {
        state.tally_updates.notify_one();
        if let Some(work) = &state.work {
            work.activity_changed(id);
        }
    }
    // A conversation that starts or settles may take the messages left for
    // it, and may have hit a usage limit or left one behind. A failure, such
    // as a usage limit, can arrive in a later frame than the settling.
    if matches!(
        &update,
        Update::PromptAvailable | Update::Activity { .. } | Update::FailureChanged
    ) && let Some(courier) = &state.mailbox
    {
        courier.wake();
    }
    // A conversation that starts, settles or can take a prompt again, as an
    // agent back from exiting can, may run what came due, and a new actor is
    // shown its schedule.
    if matches!(&update, Update::PromptAvailable | Update::Activity { .. })
        && let Some(schedules) = &state.schedules
    {
        schedules.wake();
    }
    // A live provider that starts working again or becomes idle has settled
    // its request. Unknown may mean a lost attachment, so require a
    // completed actor without retained work before clearing on exit.
    if let Some(record) = state.chats.get(&id)
        && let Some(notifications) = &state.notifications
        && record.handle.actor_identity().is_none()
        && (matches!(
            &update,
            Update::Activity {
                state: crate::agent::ActivityState::Working | crate::agent::ActivityState::Idle,
                ..
            }
        ) || (matches!(&update, Update::Observed { .. })
            && record.handle.is_completed()
            && !record.handle.owns_work()))
    {
        notifications.clear_session_waiting(id);
    }
    if let Update::Attention(evidence) | Update::AttentionContext { evidence, .. } = &update {
        if let Some(record) = state.chats.get(&id)
            && let Some(notifications) = &state.notifications
        {
            let mut event = crate::notifications::Event::session(
                id,
                record.session.launch.provider,
                record.session.launch.recipe.working_directory.clone(),
                evidence.clone(),
            );
            if let Update::AttentionContext { content, .. } = &update {
                event.content = content.clone();
            }
            notifications.record(event);
        }
        // A new request can replace the one a session waits on without a
        // change of activity; a phone's list says what each one asks.
        if evidence.kind == crate::notifications::Kind::Waiting {
            state.mobile_sessions_changed();
        }
        return;
    }
    if matches!(
        update,
        Update::Activity { .. } | Update::ConversationNameChanged | Update::FailureChanged
    ) {
        state.mobile_sessions_changed();
    }
    if matches!(update, Update::ConversationNameChanged) {
        if let Some(work) = &state.work {
            work.conversation_identity_changed(id);
        }
        if let Some(titles) = &state.channel_titles {
            titles.offer(super::workspace::titles::Target::Chat(id));
        }
        return;
    }
    if matches!(update, Update::Presentation)
        && state
            .chats
            .get(&id)
            .is_some_and(Record::unsubscribed_history)
    {
        state.recheck_history_readers();
    }
    let proof = state.proof_handle();
    let HostState { chats, clients, .. } = &mut *state;
    let Some(record) = chats.get_mut(&id) else {
        return;
    };
    // This is a request to reevaluate lifecycle state, not a cleanup receipt.
    // Check the exact current producer under HostState; a failed/retained owner
    // must not masquerade as released work. Remote proxies publish Resident
    // metadata before this callback, so this reads no helper or transcript.
    let completed = matches!(update, Update::Observed { .. }) && record.handle.is_completed();
    let released = completed && !record.handle.owns_work();
    let mobile_ended = released && !record.returning_terminal;
    let queue_ended =
        (completed && !record.returning_terminal && !record.handle.is_read_only_history())
            .then(|| record.current_session());
    if let Update::Observed { generation } = &update {
        // This update uses each hidden subscriber's own observation epoch.
        for (&client, &visible) in &record.subscribers {
            let delivery = clients.get(&client);
            if let (Some(source), Some(delivery)) = (&queue_ended, delivery) {
                let _ = delivery.push(Outbound::broadcast(
                    &proof,
                    ServerMessage::ChatQueueEnded {
                        source: source.clone(),
                        execution: record.execution_instance,
                        current: true,
                    },
                ));
            }
            if !visible {
                let observation = record.observations.entry(client).or_default();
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
    } else if !record.subscribers.is_empty() {
        let presentation = matches!(update, Update::Presentation);
        let deliveries = record
            .subscribers
            .iter()
            .filter(|&(_, &visible)| visible || !presentation)
            .filter_map(|(client, _)| clients.get(client).map(Arc::as_ref));
        let message = match &update {
            &Update::Activity { state, generation } => Some(ServerMessage::ChatActivity {
                chat_id: id,
                state,
                generation,
            }),
            Update::Presentation => Some(ServerMessage::ChatChanged { chat_id: id }),
            // Every surface keeps these values, whether or not it shows this
            // conversation, since it learns of them only as they change.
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
            // A window learns of it for every chat it holds, shown or not,
            // so a row can say the chat will run again by itself.
            Update::Schedule {
                generation,
                schedule,
            } => Some(ServerMessage::ChatSchedule {
                chat_id: id,
                generation: *generation,
                schedule: schedule.clone(),
            }),
            // Only the window that asked knows the question's identifier;
            // the rest set the answer aside.
            Update::SideAnswer(answer) => Some(ServerMessage::ChatSideAnswer {
                chat_id: id,
                answer: answer.clone(),
            }),
            _ => None,
        };
        if let Some(message) = message {
            publish(&proof, deliveries, || message);
        }
    }
    // An old producer callback can consume the shared rearm after an ACK but
    // arrive here with a pre-ACK generation. Keep waiting subscribers armed;
    // only successful delivery in their own epoch coalesces future output.
    if matches!(update, Update::Observed { .. })
        && record.subscribers.iter().any(|(client, visible)| {
            !visible
                && record
                    .observations
                    .get(client)
                    .is_none_or(|observation| !observation.notified)
        })
    {
        record.handle.observe_next_update();
    }
    // The completion flag is published after the final Activity event.
    // An overview read triggered only by Activity can still see the old row.
    if mobile_ended {
        state.mobile_chat_ended(id);
    } else if completed {
        state.mobile_sessions_changed();
    }
    drop(state);
    if completed {
        // A completed conversation leaves the live mailbox directory even
        // when its failed owner still holds work for recovery.
        super::agent_execution::mailbox::wake(&host);
    }
    if instance.is_some() && released {
        crate::daemon::wake();
    }
}
/// Hydration may contact a retained helper and must run outside HostState.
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

/// What a new subscriber is told of how the provider addresses a chat's
/// subagents, when it knows any.
pub(super) fn agent_addresses(host: &SharedHost, chat_id: TerminalId) -> Option<ServerMessage> {
    let handle = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .get(&chat_id)?
        .handle
        .clone();
    // Read outside HostState: a retained actor answers from its last
    // published metadata, a local one from its own lock.
    let addresses = handle.agent_addresses();
    (!addresses.is_empty()).then_some(ServerMessage::ChatAgentAddresses { chat_id, addresses })
}

pub(super) fn active_model(host: &SharedHost, chat_id: TerminalId) -> Option<ServerMessage> {
    let handle = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .get(&chat_id)?
        .handle
        .clone();
    let (revision, model) = handle.active_model();
    Some(ServerMessage::ChatActiveModel {
        chat_id,
        revision,
        model,
    })
}

fn current_session_snapshot(
    host: &SharedHost,
    session: Session,
    handle: Handle,
    execution_instance: uuid::Uuid,
) -> Result<ServerResponse, ProtocolError> {
    let response = session_snapshot(&session, &handle).map_err(retryable_unavailable)?;
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    if state.shutting_down
        || state.chats.get(&session.id).is_none_or(|current| {
            current.session != session
                || current.execution_instance != execution_instance
                || !current.handle.same_attachment(&handle)
        })
    {
        let changed_identity = state.chats.get(&session.id).is_some_and(|current| {
            current.session.launch.provider != session.launch.provider
                || current.session.launch.recipe != session.launch.recipe
                || current.session.launch.session_id != session.launch.session_id
        });
        return Err(if changed_identity {
            unavailable("Native attachment changed while its exact snapshot was loading")
        } else {
            retryable_unavailable("Native attachment changed while its exact snapshot was loading")
        });
    }
    Ok(response)
}

fn announce_exited_queues_after_attach(
    host: &SharedHost,
    client: ClientId,
    requested: &Session,
    attached: &Session,
    resident: uuid::Uuid,
) {
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    if state.shutting_down || attached.proof.as_ref() != Some(state.proof()) {
        return;
    }
    let Some(record) = state.chats.get(&attached.id).filter(|record| {
        record.execution_instance == resident
            && !record.returning_terminal
            && !record.handle.is_read_only_history()
            && record.subscribers.contains_key(&client)
    }) else {
        return;
    };
    let Some(delivery) = state.clients.get(&client) else {
        return;
    };
    let announce = |execution, current| {
        let _ = delivery.push(ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: None,
            proof: state.proof().clone(),
            message: ServerMessage::ChatQueueEnded {
                source: attached.clone(),
                execution,
                current,
            },
        });
    };
    if record.handle.actor_identity().is_none()
        && let Some(execution) = state
            .exited_queue_archive
            .prior_execution(requested, attached, resident)
    {
        announce(execution, false);
    }
    if completed_queue_owner(record, requested, Some(resident))
        && completed_queue_owner(record, attached, Some(resident))
    {
        announce(resident, true);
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
        Provider::Codex => "This terminal is not associated with a managed thread. Open New thread to use native and CLI views of one conversation.",
        Provider::Claude => "Claude has not published an exact live conversation yet. Retry once its live session is available; the terminal has not been stopped.",
        Provider::Omp => "OMP has not published an exact live conversation or fresh-session boundary for this terminal. The terminal has not been stopped; no recent history will be selected.",
        // Antigravity holds its conversation from the first message on, which
        // only Linux lets the daemon see; elsewhere the command line must
        // name it.
        Provider::Antigravity if cfg!(target_os = "linux") => "Antigravity hasn't started a conversation in this terminal yet. Send it a message, then switch.",
        Provider::Antigravity => "This terminal does not name its Antigravity conversation. Resume it with `agy --conversation ID` in the terminal, then switch.",
        // Muse publishes no live conversation of its own.
        Provider::Muse => "This terminal does not name its conversation, so it cannot switch to chat. Resume a conversation by its ID in the terminal, then retry.",
        };
        if provider == Provider::Codex { unavailable(message) } else { retryable_unavailable(message) }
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
        record.handle.same_attachment(&self.handle)
            && self
                .admission
                .as_ref()
                .is_some_and(|admission| admission.holds(state, record.session.id))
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
                .filter(|record| record.handle.same_attachment(&self.handle))
            else {
                return Ok(());
            };
            CloseTarget {
                only_subscriber: Some(client),
                ..CloseTarget::capture(&state, record)?
            }
        };
        close_captured_with_startup(host, target, self.admission.take()).map(|_| ())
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

/// Discovery can route an old presentation descriptor to recovery, but grants
/// no launch authority. Recovery authenticates the complete issued descriptor
/// with the holder before attaching, and never falls back to recipe execution.
pub(super) fn has_native_owner(session: &Session) -> Result<bool, ProtocolError> {
    if !matches!(session.launch.provider, Provider::Codex | Provider::Claude) {
        return Ok(false);
    }
    use crate::daemon::holder_registry::{self as registry, Kind};
    let directory = registry::directory(Kind::Native).map_err(retryable_unavailable)?;
    let socket = registry::socket(&directory, session.id);
    if session.launch.provider == Provider::Codex {
        let record = registry::execution_record(&socket).map_err(|failure| {
            retryable_unavailable(format!("Cannot read holder record: {failure}"))
        })?;
        if let Some(record) = record {
            let boot = crate::daemon::read_boot_id().map_err(|error| {
                retryable_unavailable(format!("Cannot read kernel boot: {error}"))
            })?;
            if !record.boot.as_str().is_empty() && record.boot != boot
                || chat::runtime::codex_execution_abandoned(&record.holder, &record.root)
                    .map_err(retryable_unavailable)?
            {
                return Ok(false);
            }
        }
    }
    registry::recovery_candidate(&socket, Kind::Native)
        // Unsupported retained protocols still own this allocation. Discovery
        // fences launch; only authenticated recovery may interpret its version.
        .map(|record| record.is_some())
        .map_err(retryable_unavailable)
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
        // completes, and a chat while any record of it remains.
        let held = |id: &TerminalId| {
            state.chats.contains_key(id) || terminal_claim_pending(&state, *id) || state.is_live(id)
        };
        if state.shutting_down || held(&session.id) || terminals.iter().any(held) {
            return Err(());
        }
        capacity::Reservation::closing(host, &mut state, session).map_err(|_| ())?
    };
    Ok(fence)
}

/// What a pane's Close asks of a conversation with no resident actor. An agent
/// lost with an earlier boot ends as an agent. A plain retained Claude
/// conversation an earlier boot left, with no owner, agent or launch, has
/// nothing to close. Everything else needs its exact close receipt.
pub(super) fn close_retained_from_pane(host: &SharedHost, session: &Session) -> Result<(), String> {
    if retained_actor::has_local_startup(host, session.id) {
        return native_cleanup::close_from_pane(host, session);
    }
    if super::agent_execution::close_lost_agent_from_pane(host, session)? {
        return Ok(());
    }
    let plain = matches!(
        session.native_continuity,
        chat::NativeContinuity::RetainedClaudeActor { .. }
    ) && session.launch.provider == Provider::Claude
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
/// An owner that dies - killed, crashed, out of memory, or taken down with
/// its provider - writes no receipt, and discovery deletes its record once it
/// has gone. Exact cleanup then has nothing to adopt, retire or confirm, and
/// refused every Close of the pane again, so the pane could never be closed.
///
/// An open agent that still runs as this conversation ends with it, as it
/// would have with a receipt: a person closing the pane closes the agent.
///
/// The evidence proves an absence only if nothing Cagents runs can launch a
/// writer of this conversation while it is read: the process scan judges
/// only processes that exist as it reads them. A writer is a provider
/// process naming this pane's listener allocation or the conversation.
/// - This pane's own helper is gone: [`what_holds`] reads its holder record
///   and refuses for a launch, startup, handoff or cleanup of the pane.
/// - The caller's claim on the pane, its `chat_spawning` entry, refuses every
///   Start, Resume, restore or terminal view of the pane (admission in
///   [`capacity::Reservation`], `start_publishing` and
///   `reserve_spawn_for_view_reserved`), so none launches its provider.
/// - A native chat of another pane runs its provider with only its own
///   listener in its arguments (`codex app-server --listen`), which names
///   neither, so it launches no writer of this one.
/// - A terminal running Codex's CLI on the conversation does name it. The
///   claim refuses such a terminal's spawn from any other pane, and one
///   already spawning or running holds the Close ([`codex_terminal_owner`]).
///
/// A program started outside Cagents is no launch of it, and no fence can
/// hold one back.
fn settle_lost_execution(
    host: &SharedHost,
    session: &Session,
    proof: &HostSessionProof,
) -> Result<(), String> {
    settle_lost_execution_after_startup(host, session, proof, None)
}

fn settle_lost_execution_after_startup(
    host: &SharedHost,
    session: &Session,
    proof: &HostSessionProof,
    startup: Option<&retained_actor::ClosedStartup>,
) -> Result<(), String> {
    if !claimed_for_close(&host.lock().unwrap_or_else(|p| p.into_inner()), session) {
        return Err("This conversation's Close lost its claim; it was not closed".into());
    }
    refuse_scheduled_agent(host, session)?;
    let registry = super::agent_execution::registry(host)?;
    let sources = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .retained_agent_sources(session.id)?;
    if let Some(startup) = startup
        && sources.iter().any(|source| {
            !matches!(source, crate::agent_execution::HostedSession::Chat(source) if startup.startup.matches(source))
        })
    {
        return Err("The retained startup belongs to another exact descriptor".into());
    }
    if let Some(holds) = what_holds_after_startup(host, session, proof, startup)? {
        return Err(lost_execution_refusal(session, holds));
    }
    let _ = return_listener_allocation(session);
    for source in sources {
        let crate::agent_execution::HostedSession::Chat(source) = source else {
            return Err("Retained execution ownership changed to another surface".into());
        };
        // Every descriptor of this allocation, under older conversation
        // metadata too: the evidence covers the allocation, not one descriptor.
        super::agent_execution::retired(host, &source)?;
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retire_agent_process_authority(
                &crate::agent_execution::HostedSession::Chat(source),
                true,
            )?;
    }
    Ok(())
}

/// Whether `session`'s pane is claimed, so that no Start, Resume or startup
/// of it can be admitted (see [`settle_lost_execution`]). A Codex claim must
/// also name its conversation: admission compares conversations by the
/// claim, and the process scan counts any process naming it as a writer. A
/// retained Claude actor's claim is its issued descriptor, which may predate
/// the conversation its resident confirmed; its evidence is its own roster.
fn claimed_for_close(state: &HostState, session: &Session) -> bool {
    state.chat_spawning.get(&session.id).is_some_and(|claim| {
        session.launch.provider != Provider::Codex
            || same_conversation(&claim.launch, &session.launch)
            || session.launch.session_id.is_none()
    })
}

/// A scheduled agent is its automation's to end, as when a changed boot
/// leaves one behind, so a lost conversation it runs as is not settled here.
fn refuse_scheduled_agent(host: &SharedHost, session: &Session) -> Result<(), String> {
    if let Ok(registry) = super::agent_execution::registry(host)
        && registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_for_session(session.id)?
            .is_some_and(|agent| {
                matches!(
                    agent.origin,
                    crate::agent_execution::Origin::Automation { .. }
                )
            })
    {
        return Err(SCHEDULED_AGENT.into());
    }
    Ok(())
}

/// Gives back the listener allocation of a Codex conversation whose provider
/// has ended, as its holder does when it releases. A holder that died never
/// will, and its directory would outlive the conversation. An endpoint that
/// something still serves keeps it.
fn return_listener_allocation(session: &Session) -> Result<(), String> {
    return_listener_allocation_checked(session, false)
}

fn return_listener_allocation_checked(
    session: &Session,
    require_stopped: bool,
) -> Result<(), String> {
    let Some(listener) = session
        .owned_codex_listener
        .as_ref()
        .filter(|_| session.owns_codex_listener())
    else {
        return Ok(());
    };
    if owned_listener::served(&listener.socket).map_err(|error| error.to_string())? {
        if require_stopped {
            return Err("The failed restart still serves its local listener".into());
        }
        return Ok(());
    }
    if let Some(parent) = listener.socket.parent() {
        let _ = std::fs::remove_dir(parent);
    }
    Ok(())
}

/// What still holds a conversation whose native owner ended without its
/// close receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Holds {
    /// A start, handoff or exact close is under way for it.
    InProgress,
    /// Its agent's launch, or that launch's teardown, never confirmed how it
    /// ended.
    LaunchUnconfirmed,
    /// A process of its provider survives the helper that controlled it.
    /// [`lost_processes`] says which, and can end them.
    Running,
    /// A process that could be its provider is still starting; the same
    /// Close can tell in a moment.
    Starting,
    /// Nothing proves whether something of it still runs.
    Unproved,
}

/// Why a Close of a conversation whose owner is gone was refused, and what
/// the person can do about it. Both a pane's Close and `cagents agent close`
/// show it.
fn lost_execution_refusal(session: &Session, holds: Holds) -> String {
    let provider = session.launch.provider.label();
    match holds {
        Holds::InProgress => "This conversation is still starting, moving or closing elsewhere in Cagents. Close it again once that finishes.".into(),
        Holds::LaunchUnconfirmed => format!(
            "{LOST_EXECUTION_UNPROVED}. Its agent's launch never confirmed whether {provider} started or stopped, so it and its agent were kept rather than leave {provider} running unseen."
        ),
        Holds::Running => format!(
            "{provider} is still running for this conversation, but the Cagents helper that controlled it is gone, so the conversation was kept rather than leave {provider} running unseen."
        ),
        Holds::Starting => {
            "A program on this computer was still starting, so Cagents can't yet tell whether this conversation stopped. Close it again in a moment.".into()
        }
        Holds::Unproved => format!(
            "{LOST_EXECUTION_UNPROVED}. Its Cagents helper is gone, and Cagents can't tell whether its {provider} process stopped, so it was kept rather than leave {provider} running unseen. After the computer restarts nothing of it can run, so closing it will work."
        ),
    }
}

/// The refusal for a conversation whose native owner's helper has died while
/// its provider runs on, if that is what happened to `owner`.
///
/// Nothing can ask that provider to stop any more: Release reaches only a
/// closed channel, and settling would leave it running unseen. Close says so,
/// rather than report the dead channel's I/O error, and [`lost_processes`]
/// can end what is left.
fn holder_lost_refusal(
    source: &Session,
    owner: &crate::daemon::holder_registry::Record,
) -> Result<Option<String>, String> {
    if owner.holder.is_current()
        || crate::chat::runtime::retained_actor_abandoned(&owner.holder, &owner.root)?
    {
        return Ok(None);
    }
    Ok(Some(lost_execution_refusal(source, Holds::Running)))
}

/// [`holder_lost_refusal`] for any owner of this boot registered for
/// `source`: its Codex holder, or a retained Claude helper.
///
/// With no live owner registered, the provider may still run after its
/// helper's record went: the evidence [`what_holds`] reads, such as a Codex
/// process still naming its listener, says so in the same words.
fn registered_holder_lost_refusal(
    host: &SharedHost,
    source: &Session,
) -> Result<Option<String>, String> {
    let owners = lost_owners(host, source)?;
    for owner in &owners {
        if let Some(refusal) = holder_lost_refusal(source, owner)? {
            return Ok(Some(refusal));
        }
    }
    if owners.iter().any(|owner| owner.holder.is_current()) {
        return Ok(None);
    }
    let proof = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .clone();
    Ok((what_holds(host, source, &proof)? == Some(Holds::Running))
        .then(|| lost_execution_refusal(source, Holds::Running)))
}

/// Every owner of this boot registered for `session`: its native Codex
/// holder's discovery record and its retained Claude helpers.
fn lost_owners(
    host: &SharedHost,
    session: &Session,
) -> Result<Vec<crate::daemon::holder_registry::Record>, String> {
    let boot = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .boot_id
        .clone();
    let mut owners: Vec<crate::daemon::holder_registry::Record> =
        registered_native_owner(session)?.into_iter().collect();
    if let Ok(registry) = super::agent_execution::registry(host) {
        owners.extend(
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .native_actor_owners_of(session.id)?
                .into_iter()
                .map(|(owner, _)| owner),
        );
    }
    owners.retain(|owner| owner.boot == boot);
    owners.dedup();
    Ok(owners)
}

fn registered_native_owner(
    source: &Session,
) -> Result<Option<crate::daemon::holder_registry::Record>, String> {
    use crate::daemon::holder_registry::{self as registry, Kind};
    let socket = registry::socket(&registry::directory(Kind::Native)?, source.id);
    registry::recovery_candidate(&socket, Kind::Native)
}

/// The processes still running for a conversation whose Cagents helper has
/// died, which is why its Close was refused, and with `end`, ends those
/// proved to be the conversation's first (see
/// [`crate::daemon::lost_processes`]). The person closes it again afterwards.
///
/// A conversation's processes are those in a dead helper's session or its
/// provider's process group, for every owner of this boot registered for it,
/// and for Codex the provider named by its listener directory with its group:
/// exactly what its Close counts. Only those of `end` are ended, the ones the
/// person was shown, so a process found later is shown before it is ended. A
/// conversation whose helper still runs has nothing here to end; its own
/// Close stops it.
pub(super) fn lost_processes(
    host: &SharedHost,
    session: &Session,
    end: &[crate::terminal::ipc::ProcessStart],
) -> Result<Vec<crate::terminal::ipc::LostProcess>, String> {
    // Ending holds the conversation as its Close does, so no start or handoff
    // can put a new provider where the lost one ran meanwhile.
    let _claim = if !end.is_empty() {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.chat_handoffs.contains_key(&session.id)
            || state.native_actor_startups.values().any(|startup| {
                startup.source.id == session.id || startup.requested.id == session.id
            })
        {
            return Err(lost_execution_refusal(session, Holds::InProgress));
        }
        Some(
            capacity::Reservation::closing(host, &mut state, session)
                .map_err(|_| lost_execution_refusal(session, Holds::InProgress))?,
        )
    } else {
        None
    };
    let owners = lost_owners(host, session)?;
    if owners.iter().any(|owner| owner.holder.is_current()) {
        return Err(HELPER_STILL_RUNS.into());
    }
    let listener = session
        .owned_codex_listener
        .as_ref()
        .filter(|_| session.owns_codex_listener());
    let census = || -> Result<Vec<crate::daemon::lost_processes::Survivor>, String> {
        let mut found = Vec::new();
        for owner in &owners {
            found.extend(crate::daemon::lost_processes::census(
                &owner.holder,
                &owner.root,
            )?);
        }
        if let Some(listener) = &listener {
            #[cfg(target_os = "linux")]
            let providers =
                super::upgrade_inspect::codex_listener_providers(session.id, &listener.socket)?;
            #[cfg(target_os = "macos")]
            let providers =
                crate::daemon::lost_processes::listener_providers(session.id, &listener.socket)?;
            if !providers.is_empty() {
                found.extend(crate::daemon::lost_processes::listener_census(&providers)?);
            }
        }
        // One process can be in an owner's session and name the listener;
        // it is proved if either proves it.
        found.sort_by_key(|survivor| (survivor.pid, !survivor.proved));
        found.dedup_by_key(|survivor| survivor.pid);
        Ok(found)
    };
    let found = if end.is_empty() {
        census()?
    } else {
        let chosen = end
            .iter()
            .map(|process| (process.pid, process.start))
            .collect::<Vec<_>>();
        crate::daemon::lost_processes::end(census, &chosen)?
    };
    Ok(found
        .into_iter()
        // One that has exited is collected in a moment and needs nothing.
        .filter(|survivor| !survivor.zombie)
        .map(|survivor| crate::terminal::ipc::LostProcess {
            process: crate::terminal::ipc::ProcessStart {
                pid: survivor.pid,
                start: survivor.start,
            },
            name: survivor.name,
            command: survivor.command,
            proved: survivor.proved,
        })
        .collect())
}

/// The processes a person ending what `found` lists would choose: every one
/// proved to be the conversation's, as the pane's action does.
#[cfg(test)]
fn shown(found: &[crate::terminal::ipc::LostProcess]) -> Vec<crate::terminal::ipc::ProcessStart> {
    found
        .iter()
        .filter(|process| process.proved)
        .map(|process| process.process)
        .collect()
}

/// Why [`lost_processes`] ends nothing for a conversation whose helper runs.
const HELPER_STILL_RUNS: &str =
    "This conversation's Cagents helper is still running, so closing it stops it as usual.";

/// The start of what a Close says when nothing proves a conversation whose
/// owner is gone stopped.
pub(super) const LOST_EXECUTION_UNPROVED: &str =
    "Cagents couldn't confirm this conversation stopped";

/// What a Close says of a scheduled agent's conversation whose owner is gone.
pub(super) const SCHEDULED_AGENT: &str =
    "A scheduled automation's agent runs this conversation, and only its automation can end it";

/// What still holds a conversation whose native owner ended without its
/// close receipt, if anything. Its Close settles without one only when
/// nothing does.
///
/// The owner is lost only when no start or handoff claims the conversation,
/// no unconfirmed agent launch or startup cleanup is pending for it, and
/// nothing of it can still run by the evidence an upgrade requires before
/// replacing its service: no live
/// holder record, and for Codex no process naming the conversation's
/// listener and nothing bound or served where it listens, or for a retained
/// Claude actor every registered owner gone with its process group and
/// session. A changed kernel boot proves the same. Anything else, including
/// an unavailable agent registry, is not proof of the loss.
fn what_holds(
    host: &SharedHost,
    session: &Session,
    proof: &HostSessionProof,
) -> Result<Option<Holds>, String> {
    what_holds_after_startup(host, session, proof, None)
}

fn what_holds_after_startup(
    host: &SharedHost,
    session: &Session,
    proof: &HostSessionProof,
    settled_startup: Option<&retained_actor::ClosedStartup>,
) -> Result<Option<Holds>, String> {
    // A receipt exact cleanup did not consume names another descriptor of
    // the terminal. It confirms that one's close, and says nothing either way
    // about this one, so it neither holds nor settles this Close: the evidence
    // below does.
    {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if codex_terminal_owner(&state, session).is_some()
            || state.chat_handoffs.contains_key(&session.id)
            || state.native_actor_startups.values().any(|startup| {
                (startup.source.id == session.id || startup.requested.id == session.id)
                    && settled_startup.is_none_or(|settled| {
                        !Arc::ptr_eq(&startup.context, &settled.startup.context)
                    })
            })
        {
            return Ok(Some(Holds::InProgress));
        }
    }
    if has_native_owner(session).map_err(|error| error.message)? {
        return Ok(Some(Holds::InProgress));
    }
    let (agent, owners) = {
        let registry = super::agent_execution::registry(host)?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        if registry.has_agent_launch_for_session(session.id)? {
            return Ok(Some(Holds::LaunchUnconfirmed));
        }
        (
            registry.agent_for_session(session.id)?,
            registry.native_actor_owners_of(session.id),
        )
    };
    // A startup cleanup owner retained for the agent is a launch of this boot
    // whose teardown is unconfirmed.
    if agent.as_ref().is_some_and(|agent| {
        host.lock()
            .unwrap_or_else(|p| p.into_inner())
            .execution_startups
            .contains_key(&agent.id)
    }) {
        return Ok(Some(Holds::LaunchUnconfirmed));
    }
    let mut owned_startup = None;
    if let Some(closed) = settled_startup {
        let startup = &closed.startup;
        let issued = &startup.source;
        if startup.matches(session)
            && issued.proof.as_ref() == Some(proof)
            && [session, issued].into_iter().all(|source| {
                source.terminal.is_none() && !source.native_continuity.retains_provider()
            })
            && agent.as_ref().is_none_or(|agent| agent.console.is_none())
            && owners.as_ref().is_ok_and(Vec::is_empty)
        {
            if session.owned_codex_listener.is_none()
                && issued.owned_codex_listener.is_none()
                && session.proof.as_ref().is_none_or(|saved| saved == proof)
            {
                return Ok(None);
            }
            // The holder can consume its receipt while proving this startup's
            // teardown. Inspect the issued endpoint even if Close came from
            // the original request, which may only name a bare remote.
            if closed.outcome == chat::protocol::LaunchOutcome::TeardownProved
                && let Some(owned) = &startup.owned_codex
                && issued.owns_codex_listener()
                && session.launch.session_id == issued.launch.session_id
                && let Some(listener) = &issued.owned_codex_listener
                && session
                    .recorded_codex_socket()
                    .is_none_or(|socket| socket == listener.socket)
                && session
                    .owned_codex_listener
                    .as_ref()
                    .is_none_or(|saved| saved.socket == listener.socket)
            {
                owned_startup = Some((issued, owned));
            }
        }
    }
    use super::upgrade_inspect::ExecutionEnd;
    let issued = owned_startup.map(|(issued, _)| issued);
    match super::upgrade_inspect::execution_end(session, &proof.boot_id, owners, issued) {
        ExecutionEnd::Ended => {}
        ExecutionEnd::Running => return Ok(Some(Holds::Running)),
        ExecutionEnd::Starting => return Ok(Some(Holds::Starting)),
        ExecutionEnd::Unproved => return Ok(Some(Holds::Unproved)),
    }
    if let Some((issued, owned)) = owned_startup
        && let Some(thread) = issued.launch.session_id.as_deref()
    {
        match codex_owners::writer(owned.writer_lock.as_deref(), thread) {
            Ok(Some(_)) => return Ok(Some(Holds::Running)),
            Ok(None) => {}
            Err(error) => {
                return Err(format!(
                    "{LOST_EXECUTION_UNPROVED}. Codex writer inspection failed with {error}"
                ));
            }
        }
    }
    let inspected = issued.unwrap_or(session);
    match inspected
        .owned_codex_listener
        .as_ref()
        .filter(|_| inspected.owns_codex_listener())
    {
        Some(listener)
            if owned_listener::served(&listener.socket).map_err(|error| error.to_string())? =>
        {
            Ok(Some(Holds::Running))
        }
        _ => Ok(None),
    }
}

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
    state.chat_spawning.values().any(claims)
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
            .values()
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
    replacing_login: Option<&CloseTarget>,
) -> Option<ProtocolError> {
    const MESSAGE: &str = "Native startup ownership changed before attachment publication";
    let transient = state.shutting_down
        || require_unreserved_terminals(state, session).is_err()
        || state.proof() != proof
        || state.chats.get(&session.id).is_some_and(|current| {
            current.handle.owns_work()
                && !replacing_login.is_some_and(|owner| owner.replaces_completed(current))
        });
    if transient {
        Some(retryable_unavailable(MESSAGE))
    } else if state.chat_spawning.get(&reservation_id) != Some(reservation) {
        Some(unavailable(MESSAGE))
    } else {
        None
    }
}

#[derive(Clone, Copy)]
struct UpgradeRestart<'a> {
    launch: &'a chat::Launch,
    queue_budget: &'a UpgradeRestoreQueueBudget,
}

fn start_with_execution(
    host: &SharedHost,
    client: ClientId,
    session: Session,
    source: Option<HostSessionProof>,
    terminate_source: bool,
    selection: Option<PendingBinding>,
    execution_environment: crate::terminal_ipc::ChatExecutionEnvironment,
    execution: Option<Arc<chat::protocol::ExecutionContext>>,
    upgrade_restart: Option<UpgradeRestart<'_>>,
    pane: Option<crate::terminal_ipc::PaneChatStart>,
) -> Result<ServerResponse, ProtocolError> {
    let id = session.id;
    let start = start_publishing(
        host,
        client,
        session,
        source,
        terminate_source,
        selection,
        execution_environment,
        execution,
        upgrade_restart,
        pane,
        None,
        None,
    )?;
    // Keep the startup reservation while clearing its receipt. A provider can
    // exit immediately after attachment, and the pane may then be replaced.
    let (response, _published) = start.into_response(host)?;
    finish_start(host, id, &response);
    Ok(response)
}

fn finish_start(host: &SharedHost, id: TerminalId, response: &ServerResponse) {
    // An update that stopped this conversation's failed restart reported it
    // as needing a reopen. Starting it again is that reopen.
    if matches!(response, ServerResponse::ChatAttached { session, .. } if session.id == id) {
        pane_start::finish_prepared_resume(host, id);
        super::state::retire_stopped_upgrade_chat(host, id);
    }
}

// The normal response is already assembled for IPC. Keep it inline.
#[allow(clippy::large_enum_variant)]
enum StartPublication {
    Attached(ServerResponse, Option<PublishedStart>),
    Confirming(Box<RetainedStart>),
}

impl StartPublication {
    fn into_response(
        self,
        host: &SharedHost,
    ) -> Result<(ServerResponse, Option<PublishedStart>), ProtocolError> {
        match self {
            Self::Attached(response, published) => Ok((response, published)),
            Self::Confirming(mut pending) => pending.wait(host).map(|response| (response, None)),
        }
    }
}

fn start_publishing(
    host: &SharedHost,
    client: ClientId,
    mut session: Session,
    source: Option<HostSessionProof>,
    terminate_source: bool,
    selection: Option<PendingBinding>,
    execution_environment: crate::terminal_ipc::ChatExecutionEnvironment,
    execution: Option<Arc<chat::protocol::ExecutionContext>>,
    upgrade_restart: Option<UpgradeRestart<'_>>,
    pane: Option<crate::terminal_ipc::PaneChatStart>,
    reconnect: Option<&codex_reconnect::Reconnect>,
    direct_resume: Option<(&CloseTarget, &DirectResume, Option<&Origin>)>,
) -> Result<StartPublication, ProtocolError> {
    let restart_launch = upgrade_restart.map(|restart| restart.launch);
    let login_resume = direct_resume.is_some_and(|(_, resume, _)| resume.login_refusal);
    let parked_resume =
        direct_resume.is_some_and(|(_, resume, _)| resume.parked_settings.is_some());
    let parked_codex_direct = parked_resume && session.launch.provider == Provider::Codex;
    let replacing_login =
        direct_resume.and_then(|(owner, resume, _)| resume.login_refusal.then_some(owner));
    if let Some((original, _, _)) = direct_resume {
        original.require_current(host)?;
        direct_resume_account(&original.handle)?;
    }
    let antigravity_policy = if (login_resume || parked_resume)
        && session.launch.provider == Provider::Antigravity
    {
        Some(direct_resume
                .and_then(|(original, _, _)| original.handle.stopped_antigravity_policy())
            .ok_or_else(|| retryable_unavailable(
                "The stopped Antigravity conversation's original permission policy could not be verified. Its input is kept."
            ))?)
    } else {
        None
    };
    // Reading the floor can fail transiently. The client routes an ordinary
    // start of a fenced conversation through its update resume, so a start
    // that still reaches the fence cannot pass it by repeating itself. Name no
    // action here: the pane shows the recovery it actually offers.
    if crate::upgrade::floor::load()
        .map_err(retryable_unavailable)?
        .blocks_id(session.id)
    {
        return Err(unavailable(
            "This conversation was stopped for the update, and this start cannot continue it. Its saved files are kept; nothing was restarted.",
        ));
    }
    if (login_resume || parked_resume || reconnect.is_some_and(|reopen| reopen.parked.is_some()))
        && super::agent_execution::mailbox::defers_for_update(host)
    {
        return Err(retryable_unavailable(super::agent_execution::NEW_WORK_HELD));
    }
    let login_registry = direct_resume
        .filter(|(_, resume, _)| resume.login_refusal && resume.source.launch.session_id.is_none())
        .map(|_| super::agent_execution::registry(host).map_err(retryable_unavailable))
        .transpose()?;
    // A helper may have committed installation before host publication failed.
    // Recover its durable outbox through authenticated adoption before asking
    // an unexposed startup guard to retire it without a semantic consumer.
    let pending = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        require_unreserved_terminals(&state, &session)?;
        state
            .native_actor_startups
            .get(&session.id)
            .filter(|pending| {
                !pending.local
                    && pending.matches(&session)
                    && !state.chats.contains_key(&session.id)
                    && !state.chat_spawning.contains_key(&session.id)
            })
            .cloned()
    };
    if direct_resume.is_none()
        && let Some(pending) = pending
        && has_native_owner(&pending.source)?
    {
        let response = native_recovery::restore_for_start(host, client, &pending.source)?;
        pending.context.installed();
        retained_actor::forget_startup(host, &pending.source, &pending.context);
        return Ok(StartPublication::Attached(response, None));
    }
    // A failed pre-discovery helper still owns its exact cleanup context.
    let reconciled =
        retained_actor::reconcile_startup_for_start(host, &session).map_err(setup_error)?;
    let retrying = match &reconciled {
        retained_actor::ReconciledStartup::Retained(startup) => Some(startup.as_ref()),
        _ => None,
    };
    // A named Claude Start in place of an owner an earlier boot left runs under
    // the account home that owner used.
    if session.launch.provider == Provider::Claude
        && session.launch.session_id.is_some()
        && !session.native_continuity.retains_provider()
        && super::agent_execution::registry(host).is_ok()
    {
        retained_resume::ensure_prior_boot_account_for_start(host, &session)
            .map_err(setup_error)?;
    }
    // Reserve before provider/account initialization. Pending owners recovered above
    // use their own exact reservation through restore.
    if pane.is_none() {
        // A request that has already lost its pane should not stop an idle
        // provider to make room. Recheck after reserving to fence a concurrent edit.
        pane_start::reject_stale_prepared_resume(host, session.id)?;
    }
    let mut admission = capacity::Reservation::new_with_source(
        host,
        &session,
        source.as_ref(),
        retrying,
        replacing_login,
    )?;
    if let Some(pane) = reconnect.and_then(|reconnect| reconnect.pane.as_ref()) {
        require_direct_resume_pane(host, pane)?;
    }
    if let Some((_, resume, _)) = direct_resume
        && let Some(pane) = &resume.pane
    {
        require_direct_resume_pane(host, pane)?;
    }
    if pane.is_none() {
        pane_start::validate_known_allocation(host, &session)?;
    }
    let _pane_start = pane
        .as_ref()
        .map(|pane| pane_start::Reservation::new(host, pane, &session))
        .transpose()?;
    let reservation_id = session.id;
    super::account_lifecycle::ensure_antigravity_launch(host, &session.launch.recipe)?;
    super::account_lifecycle::ensure_launch(
        host,
        &session.launch.recipe.working_directory,
        &session.launch.recipe.environment,
        &crate::account::launch_credential_overrides(&session.launch.recipe),
        true,
    )?;
    // Main has no immutable captured-home authority for legacy/native
    // reattachment. Refuse that path during mutation rather than infer it.
    let already_hosted = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .contains_key(&session.id);
    if already_hosted
        || source.is_some()
        || session.terminal.is_some()
        || !matches!(
            session.native_continuity,
            chat::NativeContinuity::ReconnectOnly
        )
    {
        super::account_lifecycle::ensure_idle(host)?;
    }
    // A managed CLI is a second view of the thread that this daemon owns.
    // Reattach that proven pair before trying to infer anything from argv or
    // the account-wide list of conversations.
    if source.is_some() || session.owns_codex_listener() {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(proof) = source.as_ref() {
            validate_proof(Some(proof), state.proof())?;
        }
        let paired = state.chats.get(&session.id).is_some_and(|record| {
            record.handle.owns_work()
                && session.launch.provider == Provider::Codex
                && record.session.launch.provider == Provider::Codex
                && record.handle.session_id() == session.launch.session_id
                && record.session.terminal.as_ref().is_some_and(|terminal| {
                    session.terminal.as_ref().is_some_and(|source| {
                        terminal.id == source.id && terminal.launch == source.launch
                    }) && state
                        .terminals
                        .get(&terminal.id)
                        .is_some_and(|live| live.session.launch == terminal.launch)
                })
        });
        if paired {
            if source.is_none() {
                validate_proof(session.proof.as_ref(), state.proof())?;
            }
            let record = state
                .chats
                .get_mut(&session.id)
                .expect("checked managed pair");
            record.subscribers.entry(client).or_insert(false);
            record
                .observations
                .entry(client)
                .or_insert_with(|| Observation {
                    after_generation: record.handle.observe_next_update(),
                    ..Observation::default()
                });
            let attachment = (
                record.session.clone(),
                record.handle.clone(),
                record.execution_instance,
            );
            drop(state);
            return current_session_snapshot(host, attachment.0, attachment.1, attachment.2)
                .map(|response| StartPublication::Attached(response, None));
        }
    }
    if !execution_environment.0.is_empty() && (source.is_some() || session.terminal.is_some()) {
        return Err(error(
            "A terminal handoff must use the proven source environment, not a client override",
        ));
    }
    if session.native_continuity.retains_provider() || has_native_owner(&session)? {
        if direct_resume.is_some() {
            return Err(retryable_unavailable(
                "The old provider still has a holder. Reopen the saved conversation from Resume.",
            ));
        }
        return native_recovery::restore_with_admission_for_start(
            host, client, &session, admission,
        )
        .map(|response| StartPublication::Attached(response, None));
    }
    if reconnect.is_none() && source.is_none() && restart_launch.is_none() {
        codex_reconnect::require_current_binding(host, client, &session)?;
    }
    let mut source_process = None;
    let mut resolved_restart_recipe = None;
    let mut source_fresh = None;
    let mut source_environment = BTreeMap::new();
    let mut source_transient = None;
    let requested_source = session.clone();
    let mut source_execution = None;
    let mut selection_authorized = selection.is_some();
    if let Some(proof) = source.as_ref() {
        let handle = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            validate_proof(Some(proof), state.proof())?;
            if let Some(record) = state.chats.get(&session.id) {
                selection_authorized |= record.handle.owns_work()
                    && record.session.launch == session.launch
                    && record
                        .session
                        .terminal
                        .as_ref()
                        .is_some_and(|terminal| terminal.id == session.id);
            }
            let record = state
                .terminals
                .get(&session.id)
                .ok_or_else(|| error("The proven source terminal no longer exists"))?;
            if record.handle.is_completed() {
                return Err(retryable_unavailable(
                    "The source agent has exited; resume its exact conversation in the terminal first",
                ));
            }
            source_environment = record.session.launch.environment.clone();
            source_transient = record.execution_environment.clone();
            record.handle.clone()
        };
        let (process, recipe, id, hint, fresh, execution) = resolve_source(
            &handle,
            session.launch.provider,
            if session.launch.provider == Provider::Codex {
                session.launch.session_id.as_deref()
            } else {
                None
            },
            selection_authorized,
            &source_environment,
            source_transient.as_ref().map(|environment| &environment.0),
        )?;
        source_execution = execution;
        if let Some(binding) = &selection {
            if !binding.authorizes(&process, &id, Instant::now()) {
                return Err(error(
                    "Conversation preview expired or its source changed; preview the intended conversation again",
                ));
            }
            let (title, cwd) = crate::agent::observe::codex_preview(&process.recovery, &id)
                .map_err(retryable_unavailable)?;
            if cwd != binding.preview.working_directory || title != binding.preview.title {
                return Err(error(
                    "Conversation metadata changed; review a fresh preview before attaching",
                ));
            }
        }
        source_process = Some(process);
        if let Some(restart) = restart_launch {
            if fresh.is_some()
                || restart.provider != session.launch.provider
                || restart.session_id.as_deref() != Some(id.as_str())
                || restart.terminal_recipe().as_ref() != Some(&recipe)
            {
                return Err(error(
                    "Restored source differs from its exact confirmed restart recipe",
                ));
            }
            resolved_restart_recipe = Some(recipe);
        } else {
            session.launch.recipe = recipe;
            session.launch.session_id = fresh.is_none().then_some(id);
        }
        source_fresh = fresh;
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        validate_proof(Some(proof), state.proof())?;
        let record = state
            .terminals
            .get_mut(&session.id)
            .ok_or_else(|| error("The proven source terminal no longer exists"))?;
        if record.set_resume_hint(hint.as_deref()) {
            state.inventory_generation += 1;
        }
    }
    // A Codex TUI remains live while its native view is detached. Switching
    // that proven source back is an attachment, never a second daemon writer.
    if source.is_some() && !terminate_source && session.launch.provider == Provider::Codex {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down {
            return Err(retryable_unavailable("Daemon is shutting down"));
        }
        validate_proof(source.as_ref(), state.proof())?;
        if let Some(record) = state.chats.get_mut(&session.id)
            && record.handle.owns_work()
        {
            if record.session.launch.provider != session.launch.provider
                || record.session.launch.recipe != session.launch.recipe
                || record.handle.session_id() != session.launch.session_id
                || record.session.terminal.as_ref().map(|terminal| terminal.id) != Some(session.id)
            {
                return Err(error(
                    "Retained chat does not match this exact Codex source",
                ));
            }
            if let std::collections::btree_map::Entry::Vacant(entry) =
                record.subscribers.entry(client)
            {
                entry.insert(false);
                record.observations.insert(
                    client,
                    Observation {
                        after_generation: record.handle.observe_next_update(),
                        ..Observation::default()
                    },
                );
            }
            let attachment = (
                record.session.clone(),
                record.handle.clone(),
                record.execution_instance,
            );
            drop(state);
            return current_session_snapshot(host, attachment.0, attachment.1, attachment.2)
                .map(|response| StartPublication::Attached(response, None));
        }
    }
    // All adapter validation happens before a source terminal can be changed.
    // Claude reads the selected home's transcript while building its adapter.
    // Classify a removed account before that read can mask it as missing
    // history. Codex also supports a live socket attachment, whose account is
    // deliberately not reauthorized; its transport is checked below instead.
    let saved_history_only = session.launch.needs_read_only_history();
    let parked_codex = if !saved_history_only
        && source.is_none()
        && session.launch.provider == Provider::Codex
        && session.proof.is_none()
        && session.launch.session_id.is_some()
    {
        parked_codex_predecessor(host, &session)?
    } else {
        None
    };
    if session.launch.provider != Provider::Codex && !saved_history_only {
        check_launch_account(&session.launch)?;
    }
    let (allocator, listeners) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        (state.proof().clone(), state.codex_listeners.clone())
    };
    let lost_daemon_reopen = source.is_none()
        && direct_resume.is_none()
        && restart_launch.is_none()
        && native_recovery::lost_daemon_chat(host, &requested_source, &allocator);
    let owned = source.is_none() && listeners.claim(&mut session, &allocator);
    let owned_socket = owned.then(|| {
        session
            .owned_codex_listener
            .as_ref()
            .unwrap()
            .socket
            .clone()
    });
    // An authenticated checkpoint may need different resume argv from the
    // immutable recipe issued to windows. Keep that execution detail out of
    // the descriptor, authority registry and runtime's installed identity.
    if let Some(restart) = restart_launch
        && (session.launch.provider != restart.provider
            || session.launch.session_id != restart.session_id
            || session
                .launch
                .terminal_recipe()
                .is_none_or(|recipe| Some(recipe) != restart.terminal_recipe()))
    {
        return Err(error(
            "Native restart launch differs from its issued conversation",
        ));
    }
    let recorded_process_launch = restart_launch.unwrap_or(&session.launch);
    // Retain the original recorded-selector admission independently of the
    // private environment used by constructors and the eventual process.
    super::account_lifecycle::ensure_launch(
        host,
        &recorded_process_launch.recipe.working_directory,
        &recorded_process_launch.recipe.environment,
        &Default::default(),
        true,
    )?;
    // History/title/account-root construction must see the same effective
    // environment as the process. Keep this launch private: neither transient
    // values nor normalized restart arguments rewrite the issued descriptor.
    // Saved read-only history receives recorded removals, never fresh defaults
    // or transient execution credentials.
    let empty_execution_environment = BTreeMap::new();
    let mut resume_launch = None;
    let mut resume_environment = None;
    if let Some((original, resume, _)) = direct_resume
        && (resume.permission_mode.is_some() || resume.login_refusal || parked_resume)
    {
        let mut launch = recorded_process_launch.clone();
        if let Some(mode) = &resume.permission_mode
            && !chat::apply_native_permission_mode(&mut launch.recipe, launch.provider, mode)
        {
            return Err(unavailable(
                "The stopped conversation's permission mode cannot be restored.",
            ));
        }
        if let Some(settings) = &resume.parked_settings
            && session.launch.provider == Provider::Antigravity
        {
            if let Some(model) = &settings.model {
                launch.recipe.arguments.push(format!("--model={model}"));
            }
            if let Some(reasoning) = &settings.reasoning {
                launch
                    .recipe
                    .arguments
                    .push(format!("--effort={reasoning}"));
            }
        }
        // Use the stopped provider's environment on the device that ran it.
        // Do not put execution credentials or late policy in the pane descriptor.
        let mut environment = original.handle.recovery_environment();
        // The recovery baseline omits login-shell PATH discovery. Keep the
        // PATH that found this provider without copying transient authority.
        if let Some(path) = original.handle.execution_environment().0.remove("PATH") {
            environment.insert("PATH".into(), path);
        }
        resume_environment = Some(environment);
        resume_launch = Some(launch);
    }
    let mut process_launch = prepare_native_process_launch(
        resume_launch.as_ref().unwrap_or(recorded_process_launch),
        (!saved_history_only && source.is_none() && resume_environment.is_none()).then(|| {
            crate::model::agent_recovery::fresh_native_environment(session.launch.provider, false)
        }),
        // A parked Codex chat was eligible only under this saved recipe and
        // daemon defaults. The window can belong to a different account.
        if saved_history_only || parked_codex.is_some() {
            &empty_execution_environment
        } else {
            &execution_environment.0
        },
        if saved_history_only {
            None
        } else {
            resume_environment.as_ref().or(source_execution.as_ref())
        },
    )?;
    if !saved_history_only && source.is_none() {
        take_current_session(
            &mut process_launch.recipe,
            &recorded_process_launch.recipe,
            &execution_environment.0,
            crate::session_environment::from_user_manager().unwrap_or_default(),
            &crate::instance::GRAPHICAL_SESSION_VARIABLES
                .iter()
                .filter_map(|name| Some(((*name).to_owned(), std::env::var(name).ok()?)))
                .collect(),
        );
    }
    #[cfg(target_os = "linux")]
    let ambient_path = if source.is_none()
        && session.terminal.is_none()
        && reconnect.is_none()
        && execution.is_none()
        && resume_environment.is_none()
        && !saved_history_only
        && !process_launch.recipe.unset_environment.contains("PATH")
    {
        // The same refresh Accounts uses, on the connection's worker and
        // before constructors or preflight inspect the provider executable.
        // A checkpoint batch can share its successor's first shell read.
        // Use the request's user-scoped launcher settings here. A saved or
        // project recipe can set provider environment, but cannot select the
        // profile the daemon's discovery shell runs.
        let caller = if parked_codex.is_some() {
            &empty_execution_environment
        } else {
            &execution_environment.0
        };
        daemon_shell_search_path(Some(caller), restart_launch.is_none()).and_then(|shell_path| {
            let selected = recorded_process_launch
                .recipe
                .environment
                .get("PATH")
                .map(String::as_str);
            let launcher = caller.get("PATH").map(String::as_str);
            resolve_provider_path(&mut process_launch.recipe, selected, launcher, &shell_path)
        })
    } else {
        None
    };
    #[cfg(target_os = "macos")]
    if source.is_none()
        && restart_launch.is_none()
        && !saved_history_only
        && session.launch.session_id.is_none()
        && !process_launch.recipe.unset_environment.contains("PATH")
        && let Some(login_path) = macos_login_search_path()
        && let Some(path) = combined_login_search_path(&process_launch.recipe, &login_path)
    {
        process_launch
            .recipe
            .environment
            .insert("PATH".into(), path);
    }
    // A begun thread's bare remote joins the account's shared daemon, which
    // owns the thread while it runs. With nothing serving that daemon, the
    // thread is reopened from its history on a listener of its own instead of
    // failing to join a daemon that is absent.
    let owned_socket = match owned_socket {
        None if !owned
            && source.is_none()
            && restart_launch.is_none()
            && direct_resume.is_none()
            && !saved_history_only
            && process_launch.provider == Provider::Codex
            && matches!(
                shared_codex_service(&process_launch, || Ok(()))?,
                SharedCodexService::Missing | SharedCodexService::Stopped
            )
            && listeners.claim_for_unserved_thread(&mut session, &allocator) =>
        {
            process_launch.recipe.arguments = session.launch.recipe.arguments.clone();
            let socket = session
                .owned_codex_listener
                .as_ref()
                .unwrap()
                .socket
                .clone();
            Some(socket)
        }
        owned_socket => owned_socket,
    };
    // Join a served listener. Before replacing a saved conversation's server,
    // prove its old execution ended and no outside process writes the thread.
    // Inspect the original descriptor before retiring any endpoint: assigning
    // a listener above grants no evidence about the execution that served it.
    let owned_socket = match owned_socket {
        Some(socket)
            if !owned_listener::served_before_retire(&socket, || {
                prepare_codex_restart(host, &requested_source, &allocator.boot_id, &process_launch)
            })
            .map_err(|failure| {
                ProtocolError::new(
                    ProtocolErrorCode::TerminalUnavailable,
                    format!("Cannot restart Codex: {failure}"),
                    true,
                )
            })? =>
        {
            Some(socket)
        }
        _ => None,
    };
    if (reconnect.is_some() || parked_codex_direct) && owned_socket.is_none() {
        return Err(retryable_unavailable(
            "The agent's Codex listener is still serving or cannot be restarted",
        ));
    }
    if process_launch.provider != Provider::Codex && !saved_history_only {
        check_launch_account(&process_launch)?;
    }
    // This map is fully materialized. Match env_clear: absent selectors stay
    // absent, and constructor admission uses the same captured removals.
    super::account_lifecycle::ensure_launch_at_directory(
        host,
        &process_launch.recipe.working_directory,
        &process_launch.recipe.environment,
        &process_launch.recipe.unset_environment,
        false,
        execution
            .as_ref()
            .and_then(|context| context.directory.as_deref()),
    )?;
    super::account_lifecycle::ensure_launch(
        host,
        &process_launch.recipe.working_directory,
        &process_launch.recipe.environment,
        &process_launch.recipe.unset_environment,
        false,
    )?;
    let claude_settings = if !saved_history_only && source.is_none() && restart_launch.is_none() {
        retained_resume::settings_for_successor(
            host,
            &requested_source,
            &process_launch,
            &allocator,
        )
        .map_err(setup_error)?
    } else {
        None
    };
    let (mut spec, mut adapter) = if let Some(owned_socket) = owned_socket {
        chat::protocol::codex::create_with_listener_for_start(&process_launch, owned_socket)
    } else if source.is_some() {
        chat::protocol::create_for_terminal_handoff(&process_launch)
    } else if let Some(policy) = &antigravity_policy {
        chat::protocol::create_for_antigravity_policy_resume(&process_launch, policy)
    } else if let Some(settings) = claude_settings {
        chat::protocol::claude::create_with_resume_settings(&process_launch, settings)
    } else if process_launch.provider == Provider::Antigravity
        && direct_resume.is_none()
        && (restart_launch.is_some() || requested_source.proof.as_ref() == Some(&allocator))
    {
        // A saved card still carries its immutable original launch. An
        // exact restart uses its later confirmed permission mode instead.
        chat::protocol::create_for_antigravity_restart(&process_launch)
    } else {
        chat::protocol::create_for_start(&process_launch)
    }
    .map_err(|message| {
        // Removal may have won after the early check while the adapter
        // was reading history. Do not hold the lifecycle lease across
        // those reads, but preserve the actionable account classification.
        check_launch_account(&session.launch)
            .err()
            .unwrap_or_else(|| setup_error(message))
    })?;
    let remote = retained_actor::enabled(session.launch.provider, &spec.transport);
    if direct_resume.is_some()
        && (remote
            || !matches!(
                spec.transport,
                chat::protocol::TransportSpec::JsonLines
                    | chat::protocol::TransportSpec::OwnedUnixWebSocket { .. }
            ))
    {
        return Err(retryable_unavailable(
            "The original provider cannot be restarted directly. Reopen the saved conversation from Resume.",
        ));
    }
    // An agent's conversation keeps its checked directory when switching
    // from a terminal. A socket attachment also needs its pin for dispatch.
    let agent_directory = if execution.is_none()
        && !matches!(spec.transport, chat::protocol::TransportSpec::History)
        && let Ok(registry) = super::agent_execution::registry(host)
    {
        super::agent_execution::working_directory::for_conversation(&registry, &session)
            .map_err(unavailable)?
            .map(|opened| (registry, opened))
    } else {
        None
    };
    let execution = match (execution, &agent_directory) {
        (Some(context), _) => Some(context),
        (None, Some((_, opened))) => Some(Arc::new(chat::protocol::ExecutionContext::new(Some(
            opened.directory.clone(),
        )))),
        (None, None) if remote || login_resume => Some(Arc::new(
            chat::protocol::ExecutionContext::capture_for_start(&spec.working_directory)
                .map_err(setup_error)?,
        )),
        (None, None) => None,
    };
    if matches!(spec.transport, chat::protocol::TransportSpec::History)
        && (source.is_some()
            || terminate_source
            || execution.is_some()
            || selection.is_some()
            || restart_launch.is_some())
    {
        return Err(error(
            "Read-only history cannot take over a provider or execute an agent run",
        ));
    }
    if !matches!(
        &spec.transport,
        chat::protocol::TransportSpec::History
            | chat::protocol::TransportSpec::UnixWebSocket { .. }
    ) {
        check_launch_account(&session.launch)?;
    }
    // Provider-specific process fields derive from the prepared launch.
    // No environment overlay may follow constructor history/title reads.
    spec.withhold_environment();
    spec.messages = crate::host::agent_execution::mailbox::recognizer(host, session.id);
    super::account_lifecycle::ensure_launch_at_directory(
        host,
        &spec.working_directory,
        &spec.environment,
        &spec.unset_environment,
        false,
        agent_directory
            .as_ref()
            .map(|(_, opened)| opened.directory.as_ref()),
    )?;
    let mut initial = adapter.initialize_for_start().map_err(setup_error)?;
    let store = chat::runtime::preflight_for_start(&spec, &mut initial).map_err(setup_error)?;
    if terminate_source && source.is_none() {
        return Err(error("Source termination requires an exact host proof"));
    }
    let (source_handle, replacing) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        require_unreserved_terminals(&state, &session)?;
        if state.shutting_down {
            return Err(retryable_unavailable("Daemon is shutting down"));
        }
        if let Some(receipt) = state.chat_handoffs.get(&session.id) {
            receipt.validate_source(&session)?;
            return Err(retryable_unavailable(
                "This chat already returned to terminal; reattach and complete that handoff instead of starting another writer",
            ));
        }
        let mut replacing = None;
        let recovering = if let Some(record) = state.chats.get(&session.id) {
            if record.returning_terminal {
                if record.session.launch.provider != session.launch.provider
                    || record.session.launch.recipe != session.launch.recipe
                    || record.handle.session_id() != session.launch.session_id
                {
                    return Err(error(
                        "Explicit recovery must retain the exact closed chat identity",
                    ));
                }
                return Err(retryable_unavailable(
                    "Retry the pending terminal handoff or explicitly close it before starting another native writer",
                ));
            }
            if record.handle.owns_work()
                && !replacing_login.is_some_and(|owner| owner.replaces_completed(record))
            {
                if record.session.launch.provider != session.launch.provider
                    || record.session.launch.recipe != session.launch.recipe
                    || record.handle.session_id() != session.launch.session_id
                {
                    return Err(error(
                        "Explicit recovery must retain the exact closed chat identity",
                    ));
                }
                return Err(retryable_unavailable(
                    "Chat already owns work; attach instead of starting another writer",
                ));
            }
            validate_proof(session.proof.as_ref(), state.proof())?;
            if record.session.launch.provider != session.launch.provider
                || record.session.launch.recipe != session.launch.recipe
                || record.handle.session_id() != session.launch.session_id
            {
                return Err(error(
                    "Explicit recovery must retain the exact closed chat identity",
                ));
            }
            if record.handle.is_completed()
                && record.handle.actor_identity().is_none()
                && !record.handle.is_read_only_history()
            {
                replacing = Some((CloseTarget::from_record(record), record.current_session()));
            }
            true
        } else {
            false
        };
        if !recovering && admission.is_none() {
            capacity::require_available(&state)?;
        }
        if (state.chat_spawning.contains_key(&session.id) && admission.is_none())
            || state.native_closing.contains_key(&session.id)
        {
            return Err(retryable_unavailable("Chat is already starting"));
        }
        for record in state.chats.values() {
            let mut launch = record.session.launch.clone();
            launch.session_id = record.handle.session_id();
            if same_conversation(&launch, &session.launch)
                && record.handle.owns_work()
                && !replacing_login.is_some_and(|owner| owner.replaces_completed(record))
            {
                return Err(retryable_unavailable(
                    "This exact conversation already has a daemon writer or unconfirmed backend work; attach to its existing chat",
                ));
            }
        }
        if state.chat_spawning.iter().any(|(id, pending)| {
            *id != session.id && same_conversation(&pending.launch, &session.launch)
        }) || retained_actor::local_startup_conflicts(&state, &session, retrying)
        {
            return Err(retryable_unavailable(
                "This exact conversation is already starting",
            ));
        }
        if let Some(id) = &session.launch.session_id {
            for (&terminal_id, record) in &state.terminals {
                if record.handle.is_completed() || (source.is_some() && terminal_id == session.id) {
                    continue;
                }
                let hint = record
                    .session
                    .resume_hint
                    .as_deref()
                    .and_then(crate::model::agent_recovery::observed_launch_from_hint);
                let recipe = hint.as_ref().unwrap_or(&record.session.launch);
                if recipe.arguments.iter().any(|arg| {
                    arg == id || arg.split_once('=').is_some_and(|(_, value)| value == id)
                }) {
                    return Err(retryable_unavailable(format!(
                        "The exact conversation is already owned by CLI terminal {terminal_id}; convert that proven source rather than launching another writer"
                    )));
                }
            }
        }
        let source_handle = if let Some(source) = source.as_ref() {
            validate_proof(Some(source), state.proof())?;
            let record = state.terminals.get(&session.id).ok_or_else(|| {
                error("Exact source terminal does not exist on the proven daemon")
            })?;
            if session.launch.provider != Provider::Codex
                && !terminate_source
                && !record.handle.is_completed()
            {
                return Err(error(
                    "This provider requires stopping the CLI before exact native resume",
                ));
            }
            let handle = record.handle.clone();
            // Capture this worker's current daemon proof, not the raw launch
            // continuity retained before it was first attached.
            let current = state.descriptor(client, session.id)?.session;
            session.terminal = Some(Box::new(if restart_launch.is_some() {
                restored_terminal_source(
                    session
                        .terminal
                        .as_ref()
                        .ok_or_else(|| error("Upgrade pair source is missing"))?,
                    &current,
                )
                .map_err(error)?
            } else {
                current
            }));
            Some(handle)
        } else {
            if state.terminals.contains_key(&session.id) && !recovering {
                return Err(error(
                    "Existing source terminal requires exact host proof; it will not be replaced implicitly",
                ));
            }
            None
        };
        session.proof = Some(state.proof().clone());
        capacity::Reservation::install(&mut admission, host, &mut state, &session)?;
        state.inventory_changed();
        (source_handle, replacing)
    };
    let mut managed_startup = None;
    let result = (|| {
        if let Some((original, _, _)) = direct_resume {
            original.require_current(host)?;
            require_same_account_for_direct_resume(original, &spec, session.launch.provider)?;
        }
        if let Some((previous, current)) = &replacing {
            previous.require_current(host)?;
            super::agent_execution::flush_observations(host, previous.source.id, previous.instance)
                .map_err(retryable_unavailable)?;
            archive_completed_queue(
                host,
                &previous.source,
                current.clone(),
                previous.instance,
                &previous.handle,
            )?;
        }
        let mut pending_fresh = None;
        let mut managed_handoff = None;
        if let Some(handle) = source_handle {
            let (current_process, current_recipe, _, _, current_fresh, current_execution) =
                resolve_source(
                    &handle,
                    session.launch.provider,
                    session.launch.session_id.as_deref(),
                    selection_authorized,
                    &source_environment,
                    source_transient.as_ref().map(|environment| &environment.0),
                )?;
            if source_process.as_ref() != Some(&current_process)
                || &current_recipe
                    != resolved_restart_recipe
                        .as_ref()
                        .unwrap_or(&session.launch.recipe)
                || current_fresh != source_fresh
                || current_execution != source_execution
            {
                return Err(error(
                    "The foreground conversation changed during handoff; no native writer was started",
                ));
            }
            if session.launch.provider != Provider::Codex && !handle.is_completed() {
                // Freeze the exact source family before the final identity check.
                // Dropping the guard on any error resumes it without losing work.
                let mut frozen = handle
                    .prepare_upgrade()
                    .map_err(|error| retryable_unavailable(error.to_string()))?;
                if !frozen.only_agent_tree(current_process.pid) {
                    return Err(retryable_unavailable(
                        "This terminal also owns unrelated jobs. Finish or move those jobs before converting the agent.",
                    ));
                }
                let (frozen_process, frozen_recipe, _, _, frozen_fresh, frozen_execution) =
                    resolve_source(
                        &handle,
                        session.launch.provider,
                        session.launch.session_id.as_deref(),
                        false,
                        &source_environment,
                        source_transient.as_ref().map(|environment| &environment.0),
                    )?;
                if frozen_process != current_process
                    || frozen_recipe != current_recipe
                    || frozen_fresh != current_fresh
                    || frozen_execution != current_execution
                {
                    return Err(error(
                        "The source changed before it was frozen; no native writer was started",
                    ));
                }
                if source_fresh.is_some() {
                    // A fresh boundary has no existing conversation to resume.
                    // Keep its exact source frozen but reversible until the new
                    // actor proves the identity needed by the durable checkpoint.
                    pending_fresh = Some((handle.clone(), frozen));
                } else {
                    let source = session.terminal.as_deref().expect("proved terminal");
                    let terminal = HostedSession::Terminal(source.clone());
                    if let Ok(registry) = super::agent_execution::registry(host) {
                        let managed = registry
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .agent_for_session(terminal.id())
                            .map_err(retryable_unavailable)?
                            .and_then(|agent| agent.session)
                            .is_some_and(|current| current.same_process(&terminal));
                        if managed {
                            if !super::model::Registry::terminal_resumes_chat(source, &session) {
                                return Err(unavailable(
                                    "The managed terminal does not name this chat's exact resume ID",
                                ));
                            }
                            managed_handoff = Some((registry, terminal));
                        }
                    }
                    stop_source(&handle, &mut frozen)?;
                    if let Some((registry, terminal)) = &managed_handoff {
                        registry
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .stop_agent_process(terminal, super::agent_execution::now())
                            .map_err(retryable_unavailable)?;
                    }
                }
            }
        }
        if source_fresh.is_some() && pending_fresh.is_none() {
            return Err(unavailable(
                "The fresh source exited before it could be frozen; no replacement was started",
            ));
        }
        {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state.shutting_down {
                return Err(retryable_unavailable(
                    "Daemon shutdown cancelled chat start; exact source/session evidence remains recoverable",
                ));
            }
        }
        spec.execution = execution.clone();
        if !matches!(spec.transport, chat::protocol::TransportSpec::History)
            && let Some(context) = &spec.execution
        {
            context
                .verify_directory_for_start(&spec.working_directory)
                .map_err(setup_error)?;
        }
        spec.withhold_environment();
        let recovery_environment = spec.environment.clone();
        #[cfg(target_os = "linux")]
        let recovery_environment = {
            let mut environment = recovery_environment;
            // A successor resolves its own ambient shell PATH. Continue to
            // compare exact recorded/client selections and account settings.
            if let Some(before_resolution) = ambient_path {
                match before_resolution {
                    Some(path) => {
                        environment.insert("PATH".into(), path);
                    }
                    None => {
                        environment.remove("PATH");
                    }
                }
            }
            environment
        };
        if let Some(original) = &parked_codex {
            require_codex_resume_environment(original, &spec, &recovery_environment)?;
        }
        if let Some(reconnect) = reconnect {
            if let Some(parked) = &reconnect.parked {
                parked
                    .validate_launch(&spec, &recovery_environment)
                    .map_err(retryable_unavailable)?;
            }
            // The owned-listener admission above proved the old execution
            // ended while this start held its reservation. Never replay its work.
            reconnect.stop_previous()?;
        }
        let delegated_source = session.clone();
        // Capability is transient process context, never a public launch
        // recipe. A fresh provider may delegate only as its real session.
        if !matches!(
            spec.transport,
            chat::protocol::TransportSpec::History
                | chat::protocol::TransportSpec::UnixWebSocket { .. }
        ) && let Ok(registry) = super::agent_execution::registry(host)
        {
            let authority = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .fresh_agent_authority(&crate::agent_execution::HostedSession::Chat(
                    session.clone(),
                ))
                .map_err(retryable_unavailable)?;
            if let Some(token) = authority.token() {
                spec.environment
                    .insert(crate::agent_execution::AUTHORITY_ENV.into(), token.into());
            }
        }
        // Equally transient: the provider's own `cagents` must reach this
        // development instance's daemon.
        if let Some(instance) = crate::instance::development_instance() {
            spec.environment.insert(
                crate::instance::DEVELOPMENT_INSTANCE_ENV.into(),
                instance.into(),
            );
        }
        // Like the capability, transient: a cagents process the provider
        // starts must not take this conversation's account for the system
        // account.
        let home_of = |name: &str| spec.environment.get(name).cloned();
        let selection = crate::account::registry::selection_marker(home_of);
        // It must keep the Claude home the reader started cagents with,
        // though, rather than take it for the default earlier cagents
        // exported to every launch.
        let system = crate::account::system_home_marker(home_of, selection.as_deref(), |name| {
            std::env::var(name).ok()
        });
        for (marker, value) in [
            (crate::account::SELECTION_MARKER, selection),
            (crate::account::SYSTEM_HOME_MARKER, system),
        ] {
            match value {
                Some(value) => {
                    spec.environment.insert(marker.into(), value);
                }
                None => {
                    spec.environment.remove(marker);
                }
            }
        }
        let execution_instance = uuid::Uuid::new_v4();
        if !matches!(
            spec.transport,
            chat::protocol::TransportSpec::History
                | chat::protocol::TransportSpec::UnixWebSocket { .. }
        ) {
            let _account = crate::account::registry::authorize_spawn(
                &spec.environment,
                None,
                &spec.program,
                &spec.arguments,
            )
            .map_err(launch_account_error)?;
            crate::agent_execution::bundled::install(
                Some(session.launch.provider),
                &spec.arguments,
                &spec.environment,
                &spec.working_directory,
            );
            if !spec.unset_environment.contains("PATH")
                && let Some(path) = crate::agent_execution::bundled::matched_path(
                    spec.environment.get("PATH").map(String::as_str),
                )
            {
                spec.environment.insert("PATH".into(), path);
            }
            // Transient like the capability: a later start reads the setting
            // again, and removes the hook an earlier start registered when it
            // has been turned off since.
            crate::agent::coauthor::apply_to_map(
                crate::agent::coauthor::enabled(),
                &mut spec.environment,
            );
        }
        // Installation and process creation each validate the selected account
        // under their own lease. Release the installation lease before startup:
        // the native holder synchronously acquires the same non-reentrant lock.
        // If removal wins between them, startup's validation refuses the launch.
        let weak = Arc::downgrade(host);
        let id = session.id;
        let owner_instance = Arc::new(std::sync::OnceLock::<uuid::Uuid>::new());
        let notified_instance = owner_instance.clone();
        let notify = move |update| {
            if let Some(instance) = notified_instance.get() {
                changed_owned(&weak, id, *instance, update);
            }
        };
        let startup_source = session.clone();
        // Validate typed bootstrap admission before reserving a retained startup.
        let prepared_identity = if remote {
            Some(adapter.prepared_launch_identity().ok_or_else(|| {
                unavailable("Retained Claude adapter lacks its prepared launch identity")
            })?)
        } else {
            None
        };
        if remote {
            let context = execution
                .clone()
                .ok_or_else(|| unavailable("Retained startup lost its pinned execution context"))?;
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state.shutting_down {
                return Err(retryable_unavailable(
                    "Daemon shutdown cancelled chat start",
                ));
            }
            require_unreserved_terminals(&state, &session)?;
            if state.native_actor_startups.contains_key(&id) {
                return Err(retryable_unavailable(
                    "An exact retained startup still owns cleanup; no second helper was started",
                ));
            }
            state.native_actor_startups.insert(
                id,
                retained_actor::Startup {
                    source: startup_source.clone(),
                    requested: requested_source.clone(),
                    context,
                    local: false,
                    owned_codex: None,
                    failed_close: None,
                },
            );
        } else if let Some(context) = execution
            .as_ref()
            .filter(|_| agent_directory.is_some() || login_resume)
        {
            managed_startup = Some(retained_actor::Startup {
                source: startup_source.clone(),
                requested: requested_source.clone(),
                context: context.clone(),
                local: true,
                owned_codex: (session.terminal.is_none()
                    && matches!(
                        spec.transport,
                        chat::protocol::TransportSpec::OwnedUnixWebSocket { .. }
                    ))
                .then(|| retained_actor::OwnedCodexStartup {
                    writer_lock: process_launch.session_id.as_deref().and_then(|thread| {
                        chat::protocol::codex::thread_writer_lock(&process_launch, thread)
                    }),
                }),
                failed_close: None,
            });
        }
        let handle = if let Some(prepared_identity) = prepared_identity {
            // The helper creates and owns the sole live reducer and Store.
            drop((adapter, initial, store));
            Handle::start_remote_owned(
                spec,
                session.clone(),
                prepared_identity,
                recovery_environment,
                notify,
            )
        } else {
            let handle = Handle::start_owned(
                spec,
                adapter,
                initial,
                store,
                session.clone(),
                recovery_environment,
                upgrade_restart.map(|restart| restart.queue_budget.clone()),
                notify,
            );
            #[cfg(test)]
            let handle = startup_tests::fail_managed_start_after_spawn(&execution, handle);
            handle
        }
        .map_err(|message| {
            check_launch_account(&session.launch)
                .err()
                .unwrap_or_else(|| retryable_unavailable(message))
        })?;
        if let Some(reconnect) = reconnect {
            let confirmed = confirm_saved_conversation(
                &handle,
                reconnect.thread(),
                true,
                Instant::now() + crate::upgrade::handoff::CODEX_RECONNECT_CONFIRMATION,
                || {
                    crate::daemon::termination_requested()
                        || host.lock().unwrap_or_else(|p| p.into_inner()).shutting_down
                },
            );
            let confirmed = confirmed.and_then(|()| {
                reconnect
                    .parked
                    .as_ref()
                    .map_or(Ok(()), |parked| parked.validate_successor(&handle))
            });
            if let Err(failure) = confirmed {
                if reconnect.parked.is_some() {
                    handle.close().map_err(|cleanup| {
                        retryable_unavailable(format!(
                            "{failure}. Provider cleanup failed: {cleanup}"
                        ))
                    })?;
                }
                return Err(retryable_unavailable(failure));
            }
        }
        if managed_handoff.is_some()
            && let Err(failure) = confirm_saved_conversation(
                &handle,
                session.launch.session_id.as_deref().expect("named source"),
                true,
                Instant::now() + Duration::from_secs(15),
                || {
                    crate::daemon::termination_requested()
                        || host.lock().unwrap_or_else(|p| p.into_inner()).shutting_down
                },
            )
        {
            let _ = handle.close();
            return Err(retryable_unavailable(failure));
        }
        if let Some((source, mut frozen)) = pending_fresh {
            let committed = confirm_fresh_session(
                &handle,
                &mut session.launch,
                Instant::now() + Duration::from_secs(10),
                || {
                    crate::daemon::termination_requested()
                        || host.lock().unwrap_or_else(|p| p.into_inner()).shutting_down
                },
            )
            .and_then(|()| {
                if host.lock().unwrap_or_else(|p| p.into_inner()).shutting_down {
                    return Err(retryable_unavailable(
                        "Daemon shutdown cancelled fresh chat handoff",
                    ));
                }
                stop_source(&source, &mut frozen)
            });
            if let Err(failure) = committed {
                let _ = handle.close();
                // The still-uncommitted pidfd guard resumes the source on drop.
                return Err(failure);
            }
        }
        if !remote {
            let confirmation = if let Some((original, resume, _)) = direct_resume {
                direct_resume_account(&original.handle)
                    .and_then(|captured| {
                        require_same_resume_account(captured, direct_resume_account(&handle)?)
                    })
                    .and_then(|()| confirm_reopened_conversation(host, &handle, &session))
                    .and_then(|()| {
                        if parked_codex_direct {
                            require_codex_idle_policy(&original.handle, &handle)?;
                        }
                        if (resume.login_refusal || resume.parked_settings.is_some())
                            && let Some(mode) = &resume.permission_mode
                            && handle.permission_mode().as_ref() != Some(mode)
                        {
                            return Err(retryable_unavailable(
                                "The provider did not confirm the stopped conversation's permission mode",
                            ));
                        }
                        Ok(())
                    })
            } else if let Some(original) = &parked_codex {
                confirm_reopened_conversation(host, &handle, &session)
                    .and_then(|()| require_codex_idle_policy(original, &handle))
            } else if lost_daemon_reopen {
                // Publish neither the replacement nor its prior descriptor
                // until the provider has answered for the exact conversation.
                confirm_reopened_conversation(host, &handle, &session)
            } else {
                Ok(())
            };
            if let Err(failure) = confirmation {
                handle.close().map_err(|cleanup| {
                    retryable_unavailable(format!(
                        "{}. Provider cleanup failed: {cleanup}",
                        failure.message
                    ))
                })?;
                return Err(failure);
            }
            handle
                .commit_native_installation()
                .map_err(retryable_unavailable)?;
        }
        if remote {
            // A converted Claude source has been positively stopped above; it
            // remains a historical alias rather than a live helper-owned view.
            if source.is_some() {
                session.terminal = None;
                handle
                    .update_native_source(session.clone(), None, None)
                    .map_err(retryable_unavailable)?;
            }
            let mut aliases = vec![
                crate::agent_execution::HostedSession::Chat(requested_source.clone()),
                crate::agent_execution::HostedSession::Chat(delegated_source.clone()),
                crate::agent_execution::HostedSession::Chat(session.clone()),
            ];
            if source.is_some()
                && let Some(terminal) = &delegated_source.terminal
            {
                aliases.push(crate::agent_execution::HostedSession::Terminal(
                    (**terminal).clone(),
                ));
            }
            session = retained_actor::publish_authenticated_source_for_start(
                host,
                &handle,
                session,
                &aliases,
                None,
                None,
                if upgrade_restart.is_some() {
                    retained_actor::Publication::UpgradeRestart
                } else if managed_handoff.is_some() {
                    retained_actor::Publication::TerminalHandoff
                } else {
                    retained_actor::Publication::Install
                },
            )
            .map_err(setup_error)?;
        }
        let execution_instance = handle
            .actor_identity()
            .map_or(execution_instance, |identity| identity.instance);
        let _ = owner_instance.set(execution_instance);
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down || require_unreserved_terminals(&state, &session).is_err() {
            let retain = state.shutting_down && remote && !state.has_committed_upgrade();
            drop(state);
            if !retain {
                let _ = handle.close();
            }
            return Err(retryable_unavailable(
                "Daemon shutdown cancelled chat start",
            ));
        }
        let observation = Observation {
            after_generation: handle.observe_next_update(),
            ..Observation::default()
        };
        let paired_terminal = session
            .terminal
            .as_ref()
            .and_then(|source| state.terminals.get(&source.id))
            .map(|record| record.handle.clone());
        let record = Record {
            execution_instance,
            console_recipe: None,
            paired_terminal,
            session,
            handle,
            source_process,
            subscribers: BTreeMap::from([(client, false)]),
            observations: BTreeMap::from([(client, observation)]),
            completion_observed: false,
            returning_terminal: false,
        };
        let reservation = state
            .chat_spawning
            .get(&reservation_id)
            .cloned()
            .ok_or_else(|| unavailable("Native startup lost its exact reservation"))?;
        let proof = state.proof().clone();
        drop(state);
        let expected_saved = if remote
            && (upgrade_restart.is_some()
                || (source.is_none()
                    && requested_source.terminal.is_none()
                    && !requested_source.native_continuity.retains_provider()))
        {
            requested_source.launch.session_id.as_deref()
        } else {
            None
        };
        // A fast named SDK failure may already prevent a snapshot. Install
        // its exact cleanup owner before observing confirmation or that error.
        let response = if expected_saved.is_some() {
            Ok(None)
        } else {
            session_snapshot(&record.session, &record.handle)
                .map(Some)
                .map_err(retryable_unavailable)
        };
        let login_limit = direct_resume
            .filter(|(_, _, origin)| login_registry.is_some() && origin.is_some())
            .and_then(|_| {
                super::agent_execution::current_chat_limit(
                    record.session.launch.provider,
                    &record.handle,
                )
            });

        // Agent and pane must follow the new provider before it becomes
        // attachable, so the store is written under the host lock. The
        // registry lock and its write turn precede the host lock.
        let mut publication_store = reconnect
            .map(|reconnect| &reconnect.registry)
            .or_else(|| managed_handoff.as_ref().map(|(registry, _)| registry))
            .or(login_registry.as_ref())
            .map(|registry| super::model::Registry::lock_for_host_writes(registry));
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(refusal) = publication_refusal(
            &state,
            &record.session,
            &proof,
            reservation_id,
            &reservation,
            replacing_login,
        ) {
            let retain = state.shutting_down && remote && !state.has_committed_upgrade();
            drop(state);
            drop(publication_store);
            if !retain {
                let _ = record.handle.close();
            }
            return Err(refusal);
        }
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                drop(state);
                drop(publication_store);
                return Err(error);
            }
        };
        if let Some((previous, _)) = &replacing
            && state
                .chats
                .get(&id)
                .is_none_or(|record| !previous.matches(record))
        {
            drop(state);
            drop(publication_store);
            let _ = record.handle.close();
            return Err(retryable_unavailable(
                "The completed chat changed before its exact replacement was installed",
            ));
        }
        if let Some((reconnect, store)) = reconnect.zip(publication_store.as_mut()) {
            let ServerResponse::ChatAttached { session, .. } =
                response.as_ref().expect("confirmed Codex snapshot")
            else {
                unreachable!("session_snapshot returns ChatAttached");
            };
            if let Err(failure) = reconnect.bind(store, &mut state, session, execution_instance) {
                drop(state);
                drop(publication_store);
                if reconnect.parked.is_some() {
                    record.handle.close().map_err(|cleanup| {
                        retryable_unavailable(format!(
                            "{failure}. Provider cleanup failed: {cleanup}"
                        ))
                    })?;
                }
                return Err(retryable_unavailable(failure));
            }
        }
        let installed_handle = record.handle.clone();
        let mut learned_login_identity = false;
        let mut accepted_login_prompt = None;
        if let Some((original, requested, retry_origin)) = direct_resume {
            if requested.login_refusal || requested.parked_settings.is_some() {
                let Some(ServerResponse::ChatAttached { snapshot, .. }) = &response else {
                    unreachable!("direct login recovery requires a confirmed snapshot");
                };
                if snapshot.exited || !snapshot.ready || record.handle.is_completed() {
                    let failure = record.handle.failure().unwrap_or_else(|| {
                        "The provider stopped before the reopened conversation could attach".into()
                    });
                    drop(state);
                    drop(publication_store);
                    let _ = record.handle.close();
                    return Err(retryable_unavailable(failure));
                }
                if requested
                    .parked_settings
                    .as_ref()
                    .is_some_and(|settings| !settings.matches(snapshot))
                {
                    drop(state);
                    drop(publication_store);
                    let _ = record.handle.close();
                    return Err(retryable_unavailable(
                        "The provider did not confirm the paused conversation's model settings",
                    ));
                }
            }
            if !requested.login_refusal
                && requested.permission_mode.is_some()
                && original.source.terminal.is_some()
            {
                let pair = state
                    .chats
                    .get(&id)
                    .ok_or_else(|| retryable_unavailable("The stopped chat disappeared"))
                    .and_then(|previous| paired_close::Owners::capture(&state, previous))
                    .and_then(|owners| {
                        owners.require_stopped_pair(record.paired_terminal.as_ref())
                    });
                if let Err(failure) = pair {
                    drop(state);
                    drop(publication_store);
                    let _ = record.handle.close();
                    return Err(failure);
                }
            }
            let Some(resume) = state
                .direct_chat_resumes
                .get_mut(&id)
                .filter(|resume| resume.execution == ResumeExecution::Stopped(original.instance))
            else {
                drop(state);
                drop(publication_store);
                let _ = record.handle.close();
                return Err(retryable_unavailable(
                    "The stopped conversation changed before its replacement was installed",
                ));
            };
            if let Some(store) = publication_store
                .as_mut()
                .filter(|_| login_registry.is_some())
            {
                let Some(ServerResponse::ChatAttached { session, .. }) = &response else {
                    unreachable!("direct login recovery requires a confirmed snapshot");
                };
                let mut persist = || {
                    if let Some(origin) = retry_origin
                        && let Some(accepted) = super::agent_execution::stage_stopped_login_prompt(
                            store,
                            &requested.source,
                            session,
                            origin,
                            login_limit.as_ref(),
                            antigravity_policy
                                .as_ref()
                                .is_none_or(|policy| policy.preserves_tool_rules()),
                        )?
                    {
                        return Ok((true, Some(accepted)));
                    }
                    stopped_login::persist_identity(store, &requested.source, session)
                        .map(|changed| (changed, None))
                };
                match persist() {
                    Ok((learned, accepted)) => {
                        learned_login_identity = learned;
                        accepted_login_prompt = accepted;
                    }
                    Err(failure) => {
                        drop(state);
                        drop(publication_store);
                        let _ = record.handle.close();
                        return Err(retryable_unavailable(failure));
                    }
                }
            }
            resume.execution = ResumeExecution::Reopened(execution_instance);
        } else {
            state.direct_chat_resumes.remove(&id);
        }
        if let Some(((_, terminal), store)) =
            managed_handoff.as_ref().zip(publication_store.as_mut())
            && let Err(failure) =
                store.handoff_agent_session(terminal, &HostedSession::Chat(record.session.clone()))
        {
            drop(state);
            drop(publication_store);
            let _ = record.handle.close();
            return Err(retryable_unavailable(failure));
        }
        let retired = state.chats.insert(id, record);
        if let Some(previous) = &retired {
            state
                .exited_queue_archive
                .forget_resident(previous.execution_instance);
        }
        state.chat_added(id);
        if retrying.is_some_and(|retrying| {
            state
                .native_actor_startups
                .get(&id)
                .is_some_and(|pending| pending.same_launch(retrying))
        }) {
            state.native_actor_startups.remove(&id);
        }
        if let Some(context) = &execution {
            context.installed();
        }
        state.inventory_changed();
        drop(state);
        drop(retired);
        drop(publication_store);
        let previous_park = if parked_codex_direct {
            direct_resume.map(|(original, _, _)| &original.source)
        } else {
            reconnect.and_then(codex_reconnect::Reconnect::parked_previous)
        };
        if let Some(previous) = previous_park
            && let Err(error) =
                crate::chat::native_holder::supersede_parked_codex_source(previous, &allocator)
        {
            tracing::warn!(%id, %error, "Could not retire the previous Codex park settings");
        }
        if let Some((registry, _)) = &managed_handoff {
            super::agent_execution::announce(host, registry);
        }
        if let Some(reconnect) = reconnect {
            super::agent_execution::announce(host, &reconnect.registry);
        }
        if learned_login_identity && let Some(registry) = &login_registry {
            super::agent_execution::announce(host, registry);
        }
        if let Some(accepted) = accepted_login_prompt
            && !super::agent_execution::mailbox::defers_for_update(host)
        {
            // The transaction admitted this as the next run. Its claim still
            // serializes with the courier, which can also start it if deferred.
            if let Err(error) = super::agent_execution::dispatch_accepted(host, accepted) {
                tracing::warn!(%id, %error, "Could not start the recovered ACP prompt");
            }
        }
        // The agent's provider now runs in the directory judged for it.
        if let Some((registry, opened)) = &agent_directory
            && let Err(error) = opened.started(registry)
        {
            tracing::warn!(chat=%id, %error, "The agent's directory was not recorded");
        }
        if remote {
            installed_handle.wake_retained_outcomes();
            retained_actor::wake(host, id);
            if let Some(expected) = expected_saved {
                return Ok(StartPublication::Confirming(Box::new(RetainedStart {
                    source: startup_source,
                    handle: installed_handle,
                    expected: expected.to_owned(),
                    instance: execution_instance,
                    context: execution
                        .clone()
                        .expect("retained startup has its execution context"),
                    admission: admission.take(),
                    upgrade_restart: upgrade_restart.is_some(),
                })));
            }
            if let Some(context) = &execution {
                retained_actor::forget_startup(host, &startup_source, context);
            }
        }
        response
            .map(|response| {
                let worker = PublishedStart {
                    handle: installed_handle,
                    admission: admission.take(),
                };
                StartPublication::Attached(response, Some(worker))
            })
            .ok_or_else(|| {
                unavailable("The saved conversation did not publish its confirmed attachment")
            })
    })();
    let result = result.map_err(|mut failure| {
        if let Some(pending) = managed_startup {
            let cleanup = pending.context.reconcile_cleanup();
            if !matches!(
                cleanup,
                Ok(chat::protocol::LaunchOutcome::NoProvider
                    | chat::protocol::LaunchOutcome::TeardownProved)
            ) {
                // Keep ownership before releasing admission, including when
                // startup failed after returning a handle but before publication.
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                state.native_actor_startups.insert(pending.source.id, pending);
                state.inventory_changed();
                failure.message.push_str(&format!(
                    ". The provider may still be starting ({cleanup:?}); close the conversation before starting it again"
                ));
            }
        }
        failure
    });
    drop(admission);
    result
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
        if !crate::agent_execution::same_chat_process(&record.session, started)
            || expected.is_some_and(|handle| !record.handle.same_actor(handle))
            || !record.provider_running()
            || record.handle.is_close_only()
            || record.handle.confirmed_session_id() != started.launch.session_id
        {
            return Err(retryable_unavailable(
                "The exact resumed Codex provider is unavailable",
            ));
        }
        record.subscribers.entry(client).or_insert(false);
        let record = &state.chats[&started.id];
        let session = record.current_session();
        if !can_reopen_codex_terminal(&session) {
            return Err(unavailable(
                "The resumed Codex conversation has no shared server for its terminal",
            ));
        }
        let recipe = session
            .launch
            .terminal_recipe()
            .expect("checked terminal recipe");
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
    if !crate::agent_execution::same_chat_process(&record.session, started)
        || expected.is_some_and(|handle| !record.handle.same_actor(handle))
        || !record.session.terminal.as_ref().is_some_and(|source| {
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
        if let Some(terminal) = &record.session.terminal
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
        if record.returning_terminal {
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
        } else if record.session.terminal.is_some() {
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
            .returning_terminal = true;
        completed
    };
    let previous_console = session.terminal.clone();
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
            let mut unpaired = session.clone();
            unpaired.launch.session_id = handle
                .confirmed_session_id()
                .or_else(|| session.launch.session_id.clone());
            chat::protocol::align_resume_identity(&mut unpaired.launch).map_err(unavailable)?;
            unpaired.native_continuity = handle.native_continuity();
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
            record.session.terminal = None;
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
                record.returning_terminal = false;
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
                record.returning_terminal = false;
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
            record.session.terminal = Some(Box::new(descriptor.session.clone()));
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
                    previous_console.as_deref(),
                    &descriptor.session,
                    switch_view,
                )
            })
            .transpose()
            .map_err(unavailable)?
            .unwrap_or(false);
        record.session.launch.session_id = before.launch.session_id.clone();
        record.source_process = source_process;
        record.returning_terminal = false;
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
                record.returning_terminal = false;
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
            record.session.terminal = None;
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
            record.session.launch.provider == session.launch.provider
                && record.handle.session_id() == session.launch.session_id
                && record
                    .session
                    .owned_codex_listener
                    .as_ref()
                    .is_some_and(|owned| owned.matches(session.id, &session.launch.recipe))
        })
        .and_then(|record| record.session.owned_codex_listener.clone());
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

struct AccountSwitchReservation {
    host: SharedHost,
    source: Session,
}

impl Drop for AccountSwitchReservation {
    fn drop(&mut self) {
        self.host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear_chat_reservation(&self.source);
    }
}

/// The original conversation an automatic account switch may close, held
/// against every other start of it until its successor starts, and the copy
/// of its history the alternate account will resume.
struct AdmittedSwitch {
    original: CloseTarget,
    reservation: AccountSwitchReservation,
    history: crate::account::handoff::Staged,
}

#[derive(Clone)]
pub(super) struct DirectResume {
    source: Session,
    execution: ResumeExecution,
    /// The last policy confirmed by the stopped ACP provider, when known.
    permission_mode: Option<String>,
    login_refusal: bool,
    parked_settings: Option<ParkedSettings>,
    pane: Option<crate::terminal_ipc::PaneResumeOrigin>,
}

#[derive(Clone)]
struct ParkedSettings {
    model: Option<String>,
    reasoning: Option<String>,
}

impl ParkedSettings {
    fn matches(&self, snapshot: &chat::Snapshot) -> bool {
        self.model
            .as_ref()
            .is_none_or(|model| snapshot.selected_model.as_ref() == Some(model))
            && self
                .reasoning
                .as_ref()
                .is_none_or(|reasoning| snapshot.reasoning.as_ref() == Some(reasoning))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResumeExecution {
    Stopped(uuid::Uuid),
    Reopened(uuid::Uuid),
}

fn terminal_handoff_source_closed(provider: Provider) -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::TerminalHandoffSourceClosed,
        format!(
            "{} stopped during the switch because the terminal cannot use its current permission mode. Resume the conversation in chat to continue.",
            provider.label(),
        ),
        false,
    )
}

/// A handoff uses the native actor's execution environment, with the paired
/// cagents path prepended by the terminal worker. Check before ending the
/// actor so an older agy can leave the conversation usable in chat.
fn check_antigravity_terminal_permissions(
    recipe: &crate::model::LaunchRecipe,
    environment: &crate::terminal_ipc::ChatExecutionEnvironment,
) -> Result<bool, &'static str> {
    use crate::agent::antigravity::{
        check_terminal_permission_support, terminal_permission_override,
    };
    if Provider::from_program(&recipe.program) != Some(Provider::Antigravity)
        || terminal_permission_override(&recipe.arguments).is_none()
    {
        return Ok(false);
    }
    let value = |name| {
        (!recipe.unset_environment.contains(name))
            .then(|| environment.0.get(name).map(String::as_str))
            .flatten()
    };
    let path = crate::agent_execution::bundled::matched_path(value("PATH"));
    check_terminal_permission_support(
        &recipe.program,
        &recipe.working_directory,
        path.as_deref()
            .or_else(|| value("PATH"))
            .map(std::ffi::OsStr::new),
        value("HOME").map(std::ffi::OsStr::new),
    )?;
    Ok(true)
}

/// Everything [`recover_account`] checks before it changes anything. An
/// automatic switch is given its original's actor and a reservation of it; an
/// explicit recovery, whose original is no longer hosted, is given nothing.
///
/// Every refusal here leaves the original exactly as it was: what is held is
/// the reservation and the staged copy of its history, which both drop with
/// the refusal. Staging may leave an empty directory for the alternate
/// account's history.
fn admit_account_recovery(
    host: &SharedHost,
    source: &Session,
    replacement: &Session,
    automatic: bool,
) -> Result<Option<AdmittedSwitch>, ProtocolError> {
    // A window may have dispatched this request before learning about the hold.
    // Check before staging history or closing the original actor.
    if super::workspace_reopening(host) {
        return Err(ProtocolError::new(
            ProtocolErrorCode::NotAdmitted,
            crate::workspace_model::WORKSPACE_WRITER_UNAVAILABLE,
            true,
        ));
    }
    if !chat::is_account_recovery(source, replacement)
        || replacement.proof.is_some()
        || replacement.owned_codex_listener.is_some()
    {
        return Err(error(
            "Account recovery must retain the exact provider, conversation and launch options",
        ));
    }
    if source.launch.provider == Provider::Antigravity {
        return Err(unavailable(
            crate::agent::antigravity::ACCOUNT_HISTORY_STAYS_HOME,
        ));
    }
    match check_launch_account(&source.launch) {
        Err(failure)
            if matches!(
                failure.code,
                ProtocolErrorCode::AccountRemoved | ProtocolErrorCode::ManagedAccountRemoved(_)
            ) => {}
        Err(failure) => return Err(failure),
        Ok(()) if automatic => {}
        Ok(()) => {
            return Err(error(
                "The original account is available; retry the saved conversation normally",
            ));
        }
    }
    if !automatic {
        return Ok(None);
    }
    if source
        .launch
        .recipe
        .environment
        .get(crate::account::routing::AUTOMATIC_MARKER)
        .map(String::as_str)
        != Some("1")
    {
        return Err(error("This conversation has an explicitly pinned account"));
    }
    let (original, reservation) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        validate_proof(source.proof.as_ref(), state.proof())?;
        let record = state.chats.get(&source.id).ok_or_else(|| {
            error("The original conversation is no longer hosted; reconnect before switching accounts")
        })?;
        if record.current_session() != *source
            || record.handle.confirmed_session_id() != source.launch.session_id
            || record.returning_terminal
            || record.paired_terminal.is_some()
            || state.chat_handoffs.contains_key(&source.id)
            || state.chat_spawning.contains_key(&source.id)
        {
            return Err(error(
                "The original conversation changed or has another live owner; account switching was paused",
            ));
        }
        let original = CloseTarget::from_record(record);
        state.chat_spawning.insert(source.id, source.clone());
        (
            original,
            AccountSwitchReservation {
                host: host.clone(),
                source: source.clone(),
            },
        )
    };
    // A refused replacement must leave the original actor and history
    // intact. The temporary source reservation drops on this error;
    // actual spawn still reauthorizes the account at its own boundary.
    // An account the registry no longer lists is the replacement's, not the
    // original's, so it is refused as any other replacement would be.
    check_launch_account(&replacement.launch)?;
    // Copy the history while the original still runs, so an alternate
    // account that cannot take it refuses before anything closes. A refused
    // copy removes itself.
    let history = crate::account::handoff::stage(source, replacement).map_err(unavailable)?;
    Ok(Some(AdmittedSwitch {
        original,
        reservation,
        history,
    }))
}

fn recover_account(
    host: &SharedHost,
    client: ClientId,
    source: Session,
    replacement: Session,
    idle_generation: Option<u64>,
    execution_environment: crate::terminal_ipc::ChatExecutionEnvironment,
) -> Result<ServerResponse, ProtocolError> {
    let automatic = idle_generation.is_some();
    // An automatic switch refused here changed nothing, so its client keeps
    // the conversation on its account. Nothing after the close below is
    // reported this way, not even the close's own refusal: once the actor has
    // taken it, the original may already be partly closed.
    let admitted =
        admit_account_recovery(host, &source, &replacement, automatic).map_err(|failure| {
            if automatic {
                failure.not_admitted()
            } else {
                failure
            }
        })?;
    let mut reservation = None;
    if let (
        Some(generation),
        Some(AdmittedSwitch {
            original,
            reservation: held,
            history,
        }),
    ) = (idle_generation, admitted)
    {
        reservation = Some(held);
        // The actor checks this generation after every previously admitted
        // command. A UI snapshot alone cannot prove a timed-out turn is idle.
        let detached = super::agent_execution::detached_work_on_close(host, source.id);
        original
            .handle
            .close_if_idle_for_resume(generation, detached)
            .map_err(unavailable)?;
        // Publish what the conversation wrote between staging and its close.
        // A failed publication leaves the source's exact close and its
        // original history available for ordinary recovery.
        let publication = history.commit_after_close();
        {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            state.direct_chat_resumes.remove(&source.id);
            if publication.is_err()
                && original.handle.actor_identity().is_none()
                && state
                    .chats
                    .get(&source.id)
                    .is_some_and(|record| original.matches(record))
            {
                state.direct_chat_resumes.insert(
                    source.id,
                    DirectResume {
                        source: source.clone(),
                        execution: ResumeExecution::Stopped(original.instance),
                        permission_mode: None,
                        login_refusal: false,
                        parked_settings: None,
                        pane: None,
                    },
                );
            }
        }
        publication.map_err(|failure| {
            ProtocolError::new(
                ProtocolErrorCode::AccountSwitchSourceClosed,
                format!("{failure}. Resume the conversation on its original account."),
                true,
            )
        })?;
    }
    {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.chats.get(&source.id).is_some_and(|record| {
            record.session.launch.provider != source.launch.provider
                || record.session.launch.recipe != source.launch.recipe
                || record.handle.session_id() != source.launch.session_id
        }) {
            return Err(error(
                "The original hosted conversation changed before account recovery",
            ));
        }
        if (!automatic && state.chat_spawning.contains_key(&source.id))
            || state
                .chats
                .get(&source.id)
                .is_some_and(|record| record.handle.owns_work())
            || state
                .terminals
                .get(&source.id)
                .is_some_and(|record| !record.handle.is_completed())
            || state.chat_handoffs.contains_key(&source.id)
        {
            return Err(error(
                "The original conversation still owns work; reconnect or close it before changing accounts",
            ));
        }
    }
    if !automatic {
        check_launch_account(&replacement.launch)?;
    }
    let id = replacement.id;
    // The checks above prove the candidate replaces the source, so it joins the
    // source's lineage, unless another of its sessions runs, before its
    // provider can delegate as anything else. Its pane sees it starting until
    // `start` below has made it resident or failed.
    let _succession = if let Ok(registry) = super::agent_execution::registry(host) {
        let succession = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .succeed(
                id,
                source.id,
                source
                    .terminal
                    .as_ref()
                    .and_then(|terminal| terminal.recovery_origin),
                |members| {
                    host.lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .any_other_live(members, source.id)
                },
            )
            .map_err(unavailable)?;
        Some(succession)
    } else {
        None
    };
    // Automatic requests hold the exclusive daemon control gate. Consume
    // the source reservation before starting its successor, whose exact
    // conversation ID intentionally matches it.
    drop(reservation.take());
    start(
        host,
        client,
        replacement,
        None,
        false,
        None,
        execution_environment,
    )?;
    let handle = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .get(&id)
        .ok_or_else(|| unavailable("The account recovery candidate disappeared"))?
        .handle
        .clone();
    let confirmation = confirm_saved_conversation(
        &handle,
        source.launch.session_id.as_deref().unwrap(),
        false,
        Instant::now() + Duration::from_secs(15),
        crate::daemon::termination_requested,
    );
    let response = confirmation.map_err(unavailable).and_then(|()| {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = attached(&state, client, id)?;
        if !record.handle.same_actor(&handle)
            || !chat::is_account_recovery(&source, &record.session)
        {
            return Err(error(
                "The account recovery candidate changed before confirmation",
            ));
        }
        let attachment = (
            record.session.clone(),
            record.handle.clone(),
            record.execution_instance,
        );
        drop(state);
        current_session_snapshot(host, attachment.0, attachment.1, attachment.2)
    });
    if let Err(failure) = response {
        if let Err(close) = process(host, client, ClientRequest::ChatClose { chat_id: id }) {
            return Err(unavailable(format!(
                "{}. The candidate could not be confirmed stopped: {}",
                failure.message, close.message
            )));
        }
        return Err(failure);
    }
    if !automatic {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state
            .direct_chat_resumes
            .get(&source.id)
            .is_some_and(|resume| resume.source == source && resume.permission_mode.is_none())
        {
            state.direct_chat_resumes.remove(&source.id);
        }
    }
    response
}

/// Reopen the exact hosted direct actor, or attach if its recovery reply
/// was lost. A missing or changed resident record proves no restart authority.
pub(in crate::host) fn resume_direct(
    host: &SharedHost,
    client: ClientId,
    source: Session,
    execution_environment: crate::terminal_ipc::ChatExecutionEnvironment,
    retry_origin: Option<&Origin>,
    pane: Option<crate::terminal_ipc::PaneResumeOrigin>,
) -> Result<ServerResponse, ProtocolError> {
    if let Some(pane) = &pane {
        require_direct_resume_pane(host, pane)?;
    }
    let (current, ended, mut resume) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        validate_proof(source.proof.as_ref(), state.proof())?;
        let changed =
            || retryable_unavailable("The original conversation changed. Reopen it from Resume.");
        if state.shutting_down
            || state.chat_handoffs.contains_key(&source.id)
            || state.chat_spawning.contains_key(&source.id)
            || state.native_closing.contains_key(&source.id)
        {
            return Err(retryable_unavailable(
                "The original conversation is changing. Try again when it settles.",
            ));
        }
        let record = state.chats.get(&source.id).ok_or_else(changed)?;
        let execution = if record.handle.is_completed() {
            ResumeExecution::Stopped(record.execution_instance)
        } else {
            ResumeExecution::Reopened(record.execution_instance)
        };
        let resume = state
            .direct_chat_resumes
            .get(&source.id)
            .filter(|resume| {
                direct_resume_source_matches(&resume.source, &source)
                    && resume.execution == execution
            })
            .cloned()
            .or_else(|| stopped_login::candidate(&state, &source))
            .or_else(|| parked_direct_resume(&state, &source))
            .ok_or_else(changed)?;
        let current = record.current_session();
        let mut expected = source.clone();
        // A resumed actor can learn its own continuity after it starts.
        expected.native_continuity = current.native_continuity.clone();
        let confirmed = record.handle.confirmed_session_id();
        if resume.login_refusal
            && matches!(execution, ResumeExecution::Reopened(_))
            && source.launch.session_id.is_none()
        {
            expected.launch.session_id = confirmed.clone();
        }
        let matching_identity = confirmed == expected.launch.session_id
            || (resume.login_refusal
                && matches!(execution, ResumeExecution::Stopped(_))
                && confirmed.is_none());
        if expected != current
            || !source.has_valid_native_continuity()
            || !matching_identity
            || (!resume.login_refusal && source.launch.session_id.is_none())
            || ((resume.login_refusal || resume.permission_mode.is_none())
                && (source.terminal.is_some() || record.paired_terminal.is_some()))
            || record.returning_terminal
            || record.handle.actor_identity().is_some()
            || record.handle.is_read_only_history()
        {
            return Err(changed());
        }
        if !resume.login_refusal
            && resume.parked_settings.is_none()
            && resume.permission_mode.is_some()
        {
            // A converted Muse pane still names its old terminal. Keep that
            // exact, stopped alias so the pane and queued input keep their ID.
            paired_close::Owners::capture(&state, record)?
                .require_stopped_pair(record.paired_terminal.as_ref())?;
        }
        if matches!(execution, ResumeExecution::Reopened(_)) {
            let record = state.chats.get_mut(&source.id).expect("checked exact chat");
            let (session, handle, instance) = record.subscribe(client);
            drop(state);
            return current_session_snapshot(host, session, handle, instance);
        }
        let ended = CloseTarget::from_record(record);
        state.direct_chat_resumes.insert(source.id, resume.clone());
        (current, ended, resume)
    };
    resume.pane = pane;
    let session = normalize_start_session(
        host,
        Session {
            native_continuity: chat::NativeContinuity::ReconnectOnly,
            ..current
        },
    )?;
    let (response, published) = start_publishing(
        host,
        client,
        session,
        None,
        false,
        None,
        execution_environment,
        None,
        None,
        None,
        None,
        Some((&ended, &resume, retry_origin)),
    )?
    .into_response(host)?;
    drop(published);
    if let ServerResponse::ChatAttached { session, .. } = &response {
        super::agent_execution::follow_restart(host, session);
    }
    Ok(response)
}

fn require_direct_resume_pane(
    host: &SharedHost,
    pane: &crate::terminal_ipc::PaneResumeOrigin,
) -> Result<(), ProtocolError> {
    super::workspace::writer(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .require_open_pane_resume_origin(pane)
        .map_err(retryable_unavailable)
}

fn confirm_reopened_conversation(
    host: &SharedHost,
    handle: &Handle,
    session: &Session,
) -> Result<(), ProtocolError> {
    let cancelled = || {
        crate::daemon::termination_requested()
            || host.lock().unwrap_or_else(|p| p.into_inner()).shutting_down
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    if let Some(expected) = session.launch.session_id.as_deref() {
        return confirm_saved_conversation(handle, expected, true, deadline, cancelled)
            .map_err(retryable_unavailable);
    }
    loop {
        if cancelled() {
            return Err(retryable_unavailable(
                "Reopening the conversation was cancelled",
            ));
        }
        if let Some(failure) = handle.failure() {
            return Err(retryable_unavailable(failure));
        }
        if handle.is_completed() {
            return Err(retryable_unavailable(
                "The provider stopped before reopening the conversation",
            ));
        }
        if handle.is_ready()
            && handle
                .confirmed_session_id()
                .as_deref()
                .is_some_and(chat::valid_acp_session_id)
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(retryable_unavailable(
                "The provider did not confirm the new conversation after sign-in",
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn require_codex_idle_policy(original: &Handle, successor: &Handle) -> Result<(), ProtocolError> {
    if original
        .codex_idle_policy()
        .is_some_and(|policy| successor.codex_idle_policy().as_ref() == Some(&policy))
    {
        Ok(())
    } else {
        Err(retryable_unavailable(
            "The reopened Codex conversation did not confirm its original permissions and service tier. The draft is kept.",
        ))
    }
}

fn direct_resume_source_matches(expected: &Session, source: &Session) -> bool {
    if expected.launch.provider != Provider::Codex || !source.has_valid_native_continuity() {
        return expected == source;
    }
    // The completed holder no longer claims live continuity. A pane can
    // still name the durable attachment it received while the holder ran.
    let mut source = source.clone();
    source
        .native_continuity
        .clone_from(&expected.native_continuity);
    expected == &source
}

fn parked_direct_resume(state: &HostState, source: &Session) -> Option<DirectResume> {
    let record = state.chats.get(&source.id)?;
    if source.proof.as_ref() != Some(state.proof())
        || !direct_resume_source_matches(&record.current_session(), source)
        || source.launch.session_id.is_none()
        || source.terminal.is_some()
        || record.paired_terminal.is_some()
        || record.returning_terminal
        || !record.handle.provider_parked()
        || record.handle.failure().is_some()
        || record.handle.launch_account_scope().is_err()
    {
        return None;
    }
    let permission_mode = match source.launch.provider {
        Provider::Antigravity => Some(
            record
                .handle
                .stopped_antigravity_policy()?
                .mode()
                .to_owned(),
        ),
        Provider::Codex
            if cfg!(target_os = "linux")
                && source.owns_codex_listener()
                && record.handle.codex_idle_policy().is_some() =>
        {
            None
        }
        _ => return None,
    };
    let (model, reasoning) = record.handle.local_model_settings()?;
    Some(DirectResume {
        source: source.clone(),
        execution: ResumeExecution::Stopped(record.execution_instance),
        permission_mode,
        login_refusal: false,
        parked_settings: Some(ParkedSettings { model, reasoning }),
        pane: None,
    })
}

pub(in crate::host) fn can_resume_parked_direct(host: &SharedHost, source: &Session) -> bool {
    parked_direct_resume(&host.lock().unwrap_or_else(|p| p.into_inner()), source).is_some()
}

/// An explicit CLI resume can use the same in-place direct recovery as a pane.
pub(in crate::host) fn can_resume_stopped_login(host: &SharedHost, source: &Session) -> bool {
    stopped_login::candidate(&host.lock().unwrap_or_else(|p| p.into_inner()), source).is_some()
}

pub(in crate::host) fn reopened_unnamed_login(
    host: &SharedHost,
    id: TerminalId,
) -> Option<Session> {
    stopped_login::reopened_unnamed(&host.lock().unwrap_or_else(|p| p.into_inner()), id)
}

/// Park only when a normal Codex resume can rebuild the same physical home
/// from the saved recipe and daemon environment, without per-start overrides.
pub(super) fn require_reproducible_codex_account(
    session: &Session,
    handle: &Handle,
) -> Result<(), ProtocolError> {
    let launch = prepare_native_process_launch(
        &session.launch,
        Some(crate::model::agent_recovery::fresh_native_environment(
            Provider::Codex,
            false,
        )),
        &BTreeMap::new(),
        None,
    )?;
    let mut spec = chat::protocol::ProcessSpec::from(&launch.recipe);
    spec.withhold_environment();
    require_codex_resume_environment(handle, &spec, &spec.environment)
}

fn require_codex_resume_environment(
    original: &Handle,
    spec: &chat::protocol::ProcessSpec,
    recovery_environment: &BTreeMap<String, String>,
) -> Result<(), ProtocolError> {
    if !crate::account::same_execution_settings(
        &original.recovery_environment(),
        recovery_environment,
    ) {
        return Err(retryable_unavailable(
            "The original Codex launch settings cannot be restored. The conversation and draft are kept.",
        ));
    }
    let captured = direct_resume_account(original)?;
    let selected = crate::account::scope::LaunchAccountScope::resolve(
        Provider::Codex,
        &spec.working_directory,
        &spec.arguments,
        |name| spec.environment.get(name).map(std::ffi::OsString::from),
    )
    .map_err(retryable_unavailable)?;
    require_same_resume_account(captured, &selected)
}

/// Prepared UI and managed sends use a fresh allocation in the predecessor's
/// exact lineage. Use the parked resident's live proof when starting it.
fn parked_codex_predecessor(
    host: &SharedHost,
    prepared: &Session,
) -> Result<Option<Handle>, ProtocolError> {
    let Ok(registry) = super::agent_execution::registry(host) else {
        return Ok(None);
    };
    let predecessors = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .session_predecessors(prepared.id)
        .map_err(retryable_unavailable)?;
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    Ok(predecessors.into_iter().find_map(|id| {
        let record = state.chats.get(&id)?;
        (record.handle.provider_parked()
            && chat::is_prepared_resume(&record.current_session(), prepared))
        .then(|| record.handle.clone())
    }))
}

fn require_same_account_for_direct_resume(
    original: &CloseTarget,
    spec: &chat::protocol::ProcessSpec,
    provider: Provider,
) -> Result<(), ProtocolError> {
    use crate::account::scope::LaunchAccountScope;
    let captured = direct_resume_account(&original.handle)?;
    let selected =
        LaunchAccountScope::resolve(provider, &spec.working_directory, &spec.arguments, |name| {
            spec.environment.get(name).map(std::ffi::OsString::from)
        })
        .map_err(retryable_unavailable)?;
    require_same_resume_account(captured, &selected)
}

fn direct_resume_account(
    handle: &Handle,
) -> Result<&crate::account::scope::LaunchAccountScope, ProtocolError> {
    handle.launch_account_scope().map_err(|_| {
        unavailable("The original account home could not be verified. Reopen the saved conversation from Resume.")
    })
}

fn require_same_resume_account(
    captured: &crate::account::scope::LaunchAccountScope,
    selected: &crate::account::scope::LaunchAccountScope,
) -> Result<(), ProtocolError> {
    if captured.queue_fingerprint() != selected.queue_fingerprint() {
        return Err(retryable_unavailable(
            "The original account home changed. Restore it before resuming the conversation.",
        ));
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    pub(super) static BEFORE_RETAINED_UPGRADE_CONFIRMATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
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
        let ready = confirm_saved_conversation(
            &self.handle,
            &self.expected,
            true,
            Instant::now() + Duration::from_secs(15),
            || {
                crate::daemon::termination_requested()
                    || host.lock().unwrap_or_else(|p| p.into_inner()).shutting_down
            },
        );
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
            saved_conversation_status(&record.handle, &self.expected, true)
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
        super::agent_execution::follow_restart(host, &session);
        Ok(session)
    }

    fn record<'a>(&self, state: &'a HostState) -> Result<&'a Record, String> {
        let record = state
            .chats
            .get(&self.source.id)
            .ok_or("The resumed conversation disappeared")?;
        if record.execution_instance != self.instance
            || !record.handle.same_attachment(&self.handle)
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
                self.record(&state)?.session.clone()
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
            if record.execution_instance != self.instance
                || !record.handle.same_attachment(&self.handle)
            {
                // A newly authenticated proxy for this same actor owns
                // cleanup. Release only our obsolete startup reservation.
                let same_actor = record.execution_instance == self.instance
                    && record.handle.same_actor(&self.handle);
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
        if let Err(cleanup) = close_captured_with_startup(host, target, self.admission.take()) {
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
    let request = match request {
        ClientRequest::ChatCommand { chat_id, command }
        | ClientRequest::ChatDeliver {
            chat_id, command, ..
        } if reads_chat_cache(&command) => {
            // Cache reads leave agent ownership unchanged. They also must not
            // hold an agent's dispatch lock while an exclusive request runs.
            return chat_command(host, client, chat_id, command, None, shared.take());
        }
        request => request,
    };
    #[cfg(target_os = "linux")]
    if let ClientRequest::ChatCommand { chat_id, command }
    | ClientRequest::ChatDeliver {
        chat_id, command, ..
    } = &request
        && defer_interactive_claim(host, client, *chat_id, command)
    {
        return process_inner(host, client, request);
    }
    super::agent_execution::interactive(host, client, request, |request| {
        process_inner(host, client, request)
    })
}

#[cfg(target_os = "linux")]
fn defer_interactive_claim(
    host: &SharedHost,
    client: ClientId,
    chat: TerminalId,
    command: &crate::chat::Command,
) -> bool {
    let (instance, handle, provider) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if !input_has_deferred_authority(&state, client, chat) {
            return false;
        }
        let record = &state.chats[&chat];
        (
            record.execution_instance,
            record.handle.clone(),
            record.session.launch.provider,
        )
    };
    if !super::agent_execution::claims_deferred_interaction(host, &handle, provider, command) {
        return true;
    }
    // The normal path claims before sending. This one records that same
    // intention against the exact attachment, without queueing the command.
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    if !input_has_deferred_authority(&state, client, chat)
        || state.workspace_deferred_native.get(&chat) != Some(&instance)
    {
        return false;
    }
    state.workspace_deferred_interaction.insert(chat, instance);
    true
}

fn input_has_deferred_authority(state: &HostState, client: ClientId, chat: TerminalId) -> bool {
    #[cfg(target_os = "linux")]
    {
        client != super::agent_execution::EXECUTION_CLIENT
            && !state.agent_clients.contains_key(&client)
            && state.chats.get(&chat).is_some_and(|record| {
                state.workspace_deferred_native.get(&chat) == Some(&record.execution_instance)
                    && record.subscribers.contains_key(&client)
                    && record.session.proof.as_ref() == Some(state.proof())
            })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (state, client, chat);
        false
    }
}

pub(super) fn read_presentation(
    host: &SharedHost,
    client: ClientId,
    chat_id: crate::model::TerminalId,
    after_generation: Option<u64>,
    shared: Option<Shared<'_>>,
) -> Result<crate::terminal_ipc::PreparedResponse, ProtocolError> {
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(receipt) = state.chat_handoffs.get(&chat_id) {
        receipt.require_attached(client)?;
        if !receipt.subscribers.get(&client).copied().unwrap_or(false) {
            return Err(error(
                "Hidden chat has no presentation stream; make it visible before reading",
            ));
        }
        return Ok(ServerResponse::ChatSnapshot {
            chat_id,
            snapshot: after_generation
                .is_none_or(|generation| generation < receipt.generation)
                .then(|| receipt.snapshot()),
        }
        .into());
    }
    let record = attached(&state, client, chat_id)?;
    if !record.subscribers.get(&client).copied().unwrap_or(false) {
        return Err(error(
            "Hidden chat has no presentation stream; make it visible before reading",
        ));
    }
    let handle = record.handle.clone();
    drop(state);
    // Presentation reads leave daemon custody unchanged. A slow retained
    // reply must let shutdown and upgrade take exclusive admission.
    drop(shared);
    // The owner asks for another read after a failure it may recover from;
    // until then the reader shows the failure.
    let response = handle
        .presentation_wire(chat_id, after_generation)
        .map_err(read_failure)?;
    // A close, detach, replacement actor, or visibility change during
    // hydration must not publish data under the old attachment.
    require_current_read_attachment(
        host,
        client,
        chat_id,
        &handle,
        "Chat attachment changed while preparing its transcript",
    )?;
    Ok(response)
}

fn require_current_read_attachment(
    host: &SharedHost,
    client: ClientId,
    chat_id: TerminalId,
    handle: &Handle,
    changed: &str,
) -> Result<(), ProtocolError> {
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    let current = attached(&state, client, chat_id)?;
    if !current.handle.same_attachment(handle)
        || !current.subscribers.get(&client).copied().unwrap_or(false)
    {
        return Err(error(changed));
    }
    Ok(())
}

fn reads_chat_cache(command: &chat::Command) -> bool {
    command.queries_file_changes() || matches!(command, chat::Command::ReadTextCopy { .. })
}

/// Runs `command` in the chat `chat_id`, once under `delivery` where it has
/// one.
fn chat_command(
    host: &SharedHost,
    client: ClientId,
    chat_id: crate::model::TerminalId,
    command: crate::chat::Command,
    delivery: Option<crate::chat::DeliveryKey>,
    shared: Option<Shared<'_>>,
) -> Result<ServerResponse, ProtocolError> {
    let reads_cache = reads_chat_cache(&command);
    let gives_work = command.gives_work();
    let delivery = delivery.filter(|_| gives_work);
    let (handle, deliveries, registry, reopening, awaits_prompt_receipt) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down {
            return Err(unavailable("Daemon is shutting down"));
        }
        let record = attached(&state, client, chat_id)?;
        if reads_cache && !record.subscribers.get(&client).copied().unwrap_or(false) {
            return Err(error(chat::failure::cache_read::HIDDEN));
        }
        let handle = record.handle.clone();
        let deliveries = delivery.and_then(|_| state.chat_deliveries.clone());
        let reopening = input_has_deferred_authority(&state, client, chat_id);
        let registry = delivery.and_then(|_| state.execution_registry.clone());
        let awaits_prompt_receipt = command.awaits_prompt_receipt(record.session.launch.provider);
        (
            handle,
            deliveries,
            registry,
            reopening,
            awaits_prompt_receipt,
        )
    };
    #[cfg(not(target_os = "linux"))]
    let _ = reopening;
    // The daemon keeps the schedules native chats set through it: a stop
    // takes effect here at once, whatever the agent is doing, and only the
    // daemon shows a conversation its schedule or runs it.
    match &command {
        chat::Command::StopScheduled(stop) => {
            if !handle.stops_schedule() {
                return Err(error(chat::SCHEDULE_UNOWNED));
            }
            super::schedules::stop(host, chat_id, stop).map_err(unavailable)?;
            return Ok(ServerResponse::Accepted);
        }
        chat::Command::RunMissed(run) => {
            if !handle.stops_schedule() {
                return Err(error(chat::SCHEDULE_UNOWNED));
            }
            // What it missed runs only once the person resumed the agent.
            if handle.is_completed() {
                return Err(error(super::schedules::EXITED));
            }
            super::schedules::run_missed(host, chat_id, run).map_err(unavailable)?;
            return Ok(ServerResponse::Accepted);
        }
        chat::Command::ShowSchedule(_) | chat::Command::RunScheduled { .. } => {
            return Err(error(
                "Only cagents shows and runs a conversation's schedule",
            ));
        }
        _ => {}
    }
    if reads_cache {
        // These reads leave daemon custody unchanged, like a transcript read.
        drop(shared);
        // Text copies also read in the background to lay out long messages,
        // so only the Files changed reads a person starts take the marker.
        #[cfg(feature = "development")]
        if !matches!(command, chat::Command::ReadTextCopy { .. })
            && let Some(reason) = super::client::refuse_chat_cache_read()
        {
            return Err(error(reason));
        }
        let response = match &command {
            chat::Command::ReadTextCopy { source, offset } => {
                let page = handle.text_copy(source, *offset).map_err(unavailable)?;
                ServerResponse::ChatTextCopy { chat_id, page }
            }
            _ => match handle.file_query(&command).map_err(read_failure)? {
                chat::FileChangeReply::Files(summary) => {
                    ServerResponse::ChatFileChanges { chat_id, summary }
                }
                chat::FileChangeReply::Patches(page) => {
                    ServerResponse::ChatFileChangePatches { chat_id, page }
                }
            },
        };
        require_current_read_attachment(
            host,
            client,
            chat_id,
            &handle,
            chat::failure::cache_read::ATTACHMENT_CHANGED,
        )?;
        return Ok(response);
    }
    let parked_before_input = std::cell::Cell::new(false);
    let begin = || {
        super::agent_execution::admit_chat_input(host, chat_id, &handle).inspect_err(|error| {
            parked_before_input.set(matches!(
                error,
                chat::runtime::Rejection::Refused(reason) if reason == chat::failure::PARKED_BEFORE_INPUT
            ));
        })
    };
    let outcome = if let Some(key) = delivery {
        use chat::failure::delivery::DELIVERY_NOT_SENT;
        let deliveries = deliveries.ok_or_else(|| unavailable(DELIVERY_NOT_SENT))?;
        // Explicit resume can allocate a new chat ID for the same lineage.
        // Look it up outside the host lock, just like the ledger writes.
        let lineage = match registry {
            Some(registry) => registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .session_lineage(chat_id),
            // Preserve the delivery key's canonical lineage across reopen.
            // Falling back to the pane ID would replay previously sent input.
            #[cfg(target_os = "linux")]
            None if reopening => super::model::Registry::read_reopening_workspace(|registry| {
                registry.session_lineage(chat_id)
            }),
            None => return Err(unavailable(DELIVERY_NOT_SENT)),
        }
        .map_err(|error| {
            tracing::error!(%chat_id, %error, "cannot read the message delivery lineage");
            unavailable(DELIVERY_NOT_SENT)
        })?
        .map_or(chat_id, |lineage| lineage.0);
        handle.deliver(&deliveries, lineage, command, key, || {
            begin().map(|work| move |accepted| work.finish(accepted))
        })
    } else if gives_work {
        begin().and_then(|work| {
            let result = handle.try_command(command);
            work.finish(!matches!(
                &result,
                Err(chat::runtime::Rejection::Refused(_))
            ));
            result
        })
    } else {
        handle.try_command(command)
    };
    outcome.map_err(|error| {
        if parked_before_input.get()
            && matches!(&error, chat::runtime::Rejection::Refused(reason) if reason == chat::failure::PARKED_BEFORE_INPUT)
        {
            error_with(ProtocolErrorCode::NotAdmitted, chat::failure::PARKED_BEFORE_INPUT)
        } else if awaits_prompt_receipt && matches!(error, chat::runtime::Rejection::Unacknowledged(_)) {
            unavailable(chat::failure::delivery::LOST_DELIVERY_OUTCOME)
        } else {
            unavailable(String::from(error))
        }
    })?;
    Ok(ServerResponse::Accepted)
}

/// The person's answer to the request `token` names, given outside the
/// conversation: completed as the desktop completes one and handed to the
/// conversation's actor, which takes it only while that exact request is
/// still pending.
pub(super) fn answer_pending(
    host: &SharedHost,
    authority: &crate::agent_execution::Authority,
    chat_id: TerminalId,
    token: &str,
    action: String,
    answers: Vec<chat::Answer>,
    expires_at_ms: u64,
) -> Result<(), ProtocolError> {
    if authority.token().is_some() {
        return Err(ProtocolError::new(
            ProtocolErrorCode::PermissionDenied,
            "Only the person can answer from outside a conversation, not an agent",
            false,
        ));
    }
    let gone = || {
        pending_refusal(chat::runtime::Rejection::Refused(
            chat::REVIEW_SUPERSEDED.into(),
        ))
    };
    let handle = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .get(&chat_id)
        .map(|record| record.handle.clone())
        .ok_or_else(gone)?;
    let expected = handle
        .requests()
        .into_iter()
        .find(|request| request.token() == token)
        .ok_or_else(gone)?;
    // Refused here as well as by the conversation, so that a refused answer
    // never wakes a stopped one, and so that a retained helper that predates
    // reading its answers plainly takes none.
    let lasting = !expected.answers_alone(&action);
    let plain = handle.plain_answer(&expected.id, &action).is_some();
    let answer = expected
        .complete_answer(action, answers)
        .map_err(|error| error_with(ProtocolErrorCode::InvalidRequest, error.to_string()))?;
    if lasting {
        return Err(pending_refusal(chat::runtime::Rejection::Refused(
            chat::ANSWER_LASTING.into(),
        )));
    }
    if !plain {
        return Err(pending_refusal(chat::runtime::Rejection::Refused(
            chat::ANSWER_NOT_PLAIN.into(),
        )));
    }
    let pending = chat::PendingAnswer {
        expected,
        answer,
        expires_at_ms,
    };
    super::agent_execution::submit_work(Some(host), chat_id, &handle, || {
        handle.answer_pending(pending)
    })
    .map_err(pending_refusal)
}

/// How a conversation's refusal of an answer given outside it reads to the
/// sender: a request no longer pending as read is gone, a lasting or wider
/// permission, or an action that neither allows nor refuses the request, is
/// not admitted, and an answer not given is retryable
/// `TerminalUnavailable`. One the conversation took without confirming is
/// `TerminalUnavailable` that is not retryable: it may have been given.
fn pending_refusal(rejection: chat::runtime::Rejection) -> ProtocolError {
    use chat::runtime::Rejection;
    match rejection {
        Rejection::Refused(reason) if reason == chat::REVIEW_SUPERSEDED => ProtocolError::new(
            ProtocolErrorCode::TerminalNotFound,
            chat::REVIEW_SUPERSEDED,
            false,
        ),
        Rejection::Refused(reason)
            if reason == chat::ANSWER_LASTING || reason == chat::ANSWER_NOT_PLAIN =>
        {
            error_with(ProtocolErrorCode::NotAdmitted, reason)
        }
        Rejection::Refused(reason) => retryable_unavailable(reason),
        Rejection::Unacknowledged(_) => unavailable(chat::ANSWER_UNCONFIRMED),
    }
}

fn error_with(code: ProtocolErrorCode, message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(code, message, false)
}

fn resume_registry(
    host: &SharedHost,
    origin: Option<&crate::terminal_ipc::PaneResumeOrigin>,
) -> Result<super::agent_execution::SharedRegistry, ProtocolError> {
    if origin.is_some() {
        super::workspace::writer(host)
    } else {
        super::agent_execution::registry(host).map_err(retryable_unavailable)
    }
}

fn matches_resume_origin(origin: &crate::terminal_ipc::PaneResumeOrigin, source: &Session) -> bool {
    crate::workspace_model::views::same_source_kind(
        &crate::model::CardKind::Chat(origin.source.clone()),
        &crate::model::CardKind::Chat(source.clone()),
    )
}

/// A named Claude retry may discover its issued proof and continuity in the
/// daemon before the window heard the original start acknowledge them.
fn matches_pane_retry_owner(
    host: &SharedHost,
    origin: &crate::terminal_ipc::PaneResumeOrigin,
    hosted: &Session,
) -> bool {
    let requested = &origin.source;
    if requested.launch.provider != Provider::Claude
        || requested.launch.session_id.is_none()
        || requested.terminal.is_some()
        || requested.owned_codex_listener.is_some()
        || requested.native_continuity != chat::NativeContinuity::ReconnectOnly
    {
        return false;
    }
    let state = host.lock().unwrap_or_else(|poison| poison.into_inner());
    if hosted.proof.as_ref() != Some(state.proof())
        || requested
            .proof
            .as_ref()
            .is_some_and(|proof| proof != state.proof())
    {
        return false;
    }
    let mut original = hosted.clone();
    original.proof.clone_from(&requested.proof);
    original.native_continuity = chat::NativeContinuity::ReconnectOnly;
    if !matches_resume_origin(origin, &original) {
        return false;
    }
    if let Some(record) = state.chats.get(&hosted.id) {
        return record.current_session() == *hosted
            && (record.handle.owns_work()
                || state
                    .native_actor_startups
                    .get(&hosted.id)
                    .is_some_and(|pending| {
                        matches_resume_origin(origin, &pending.requested)
                            && pending
                                .failed_close
                                .as_ref()
                                .is_some_and(|target| target.matches(record))
                    }));
    }
    state.chat_spawning.get(&hosted.id) == Some(&original)
        && !state.chat_releases.contains(&hosted.id)
        && state.historical_chat_retirements.get(&hosted.id) != Some(&original)
}

fn prepare_resume(
    host: &SharedHost,
    source: Session,
    origin: Option<&crate::terminal_ipc::PaneResumeOrigin>,
    queue: Option<&mut Option<chat::ExitedQueue>>,
    require_open: bool,
) -> Result<Session, ProtocolError> {
    if let Some(origin) = origin {
        let registry = resume_registry(host, Some(origin))?;
        let mut store = registry.lock().unwrap_or_else(|poison| poison.into_inner());
        if require_open {
            store.require_open_pane_resume_origin(origin)
        } else {
            store.require_pane_resume_origin(origin)
        }
        .map_err(retryable_unavailable)?;
    }
    pane_start::reject_stale_prepared_resume(host, source.id)?;
    if !require_open && let Some(session) = floor_history::prepare_resume(host, &source, origin)? {
        return Ok(session);
    }
    let hosted_retry = match origin {
        Some(origin) if !matches_resume_origin(origin, &source) => {
            if queue.is_some() || !matches_pane_retry_owner(host, origin, &source) {
                return Err(error("The pane does not own this conversation"));
            }
            true
        }
        _ => false,
    };
    let proof = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .clone();
    let unnamed = source.has_unnamed_retained_claude_actor();
    if !source.has_valid_native_continuity() || (source.launch.session_id.is_none() && !unnamed) {
        return Err(error("Saved conversation has invalid continuity evidence"));
    }
    if let Some(session) =
        retained_actor::prepare_failed_start_for_start(host, &source).map_err(setup_error)?
    {
        return Ok(session);
    }
    if let Some(session) = capacity::prepare_saved_history(host, &source)? {
        return Ok(session);
    }
    if hosted_retry {
        // The alias authorizes attachment or exact failed-start cleanup.
        // It never creates a successor from an unacknowledged launch.
        return Ok(source);
    }
    // A card still attached to an actor whose provider exited under
    // this daemon resumes the same way as one a daemon stop ended:
    // the exited actor is retired as a stop first, so the checks
    // below find its verified retirement rather than a present owner.
    retained_actor::finish_exited_attachment_for_start(host, &source).map_err(setup_error)?;
    // An unnamed pane resumes the conversation its ended actors
    // confirmed, through the same checks as a named one; when they
    // confirmed none, every actor's end is already proved and the
    // pane starts a conversation in place.
    let ended = source.clone();
    let mut source = source;
    let mut unconfirmed = false;
    if unnamed {
        match retained_resume::unnamed_conversation_for_start(host, &source).map_err(setup_error)? {
            Some(conversation) => source.launch.session_id = Some(conversation),
            None => unconfirmed = true,
        }
    }
    // Classify retained Claude execution before generic discovery:
    // an exited helper may still await its original parent's wait.
    // Errors/unproved exit never fall back to treating it as live.
    let retirement = if unconfirmed {
        retained_resume::ResumeRetirement::Abandoned
    } else if source.launch.provider == Provider::Claude {
        retained_resume::inspect_resume_retirement_for_start(host, &source).map_err(setup_error)?
    } else {
        retained_resume::ResumeRetirement::Unclassified
    };
    // A helper whose daemon exited between closing its provider and
    // retiring it finishes that exit here, then classifies as retired.
    let retirement = if !retirement.is_classified()
        && retained_actor::finish_interrupted_exit_of_for_start(host, &ended)
            .map_err(setup_error)?
    {
        retained_resume::inspect_resume_retirement_for_start(host, &source).map_err(setup_error)?
    } else {
        retirement
    };
    if let Some(queue) = queue {
        *queue = if unconfirmed
            && ended
                .proof
                .as_ref()
                .is_some_and(|saved| saved.boot_id == proof.boot_id)
        {
            // Failure to read optional input must not block the independently
            // proved start of a conversation that Claude never confirmed.
            retained_actor::unconfirmed_exited_queue(host, &ended, &proof)
                .unwrap_or_else(|error| {
                    tracing::debug!(session = %ended.id, %error, "could not replay the final queued messages");
                    None
                })
        } else {
            retirement.final_queue(&ended)
        };
    }
    // A present owner must be restored, not replaced. Missing evidence
    // is never proof of a completed close; a runtime record left by a
    // proved retired or abandoned actor is not a present owner.
    if !retirement.is_classified() && has_native_owner(&ended)? {
        return Ok(ended);
    }
    if source.launch.provider == Provider::Codex {
        let parked = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chats
            .get(&source.id)
            .filter(|record| record.handle.provider_parked())
            .map(|record| record.handle.clone());
        if let Some(handle) = parked {
            require_reproducible_codex_account(&source, &handle)?;
        }
    }
    if prepare_shared_codex_join(host, &source)? {
        return Ok(source);
    }
    // A kernel boot change proves every process from the saved boot
    // is gone. Unlike missing runtime files within the same boot, it
    // authorizes an exact disk resume without its ephemeral receipt.
    let previous_boot = source.launch.provider != Provider::Codex
        && source
            .proof
            .as_ref()
            .is_some_and(|previous| previous.is_complete() && previous.boot_id != proof.boot_id);
    let unstarted = if previous_boot || unconfirmed {
        None
    } else {
        retained_resume::unstarted_for_start(host, &source).map_err(setup_error)?
    };
    // An unrecorded successor has no agent to take over, but the pane it
    // came from still needs to fence the later Start request.
    if unstarted == Some(retained_resume::Unstarted::Unrecorded) {
        if require_open {
            return Err(retryable_unavailable(
                "The pane's parked conversation changed before it could reopen",
            ));
        }
        let mut session = source;
        session.id = TerminalId::new();
        let registry = resume_registry(host, origin)?;
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .prepare_unrecorded_chat_successor(session.id, &ended, origin, |members| {
                host.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .any_other_live(members, ended.id)
            })
            .map_err(retryable_unavailable)?;
        return Ok(session);
    }
    let closed =
        if previous_boot || unconfirmed || unstarted == Some(retained_resume::Unstarted::InLineage)
        {
            true
        } else if source.launch.provider == Provider::Claude {
            retained_resume::prepare_resume_verified_for_start(host, &source, retirement.verified())
                .map_err(setup_error)?
        } else {
            // An owner lost without its receipt was closed all the same,
            // proved while no start or close can take its allocation.
            chat::native_holder::closed_source(&source, &proof)
                .map_err(retryable_unavailable)?
                .is_some_and(|(_, paired_closed)| paired_closed)
                || match reserve_unhosted_allocation(host, &source, None) {
                    Ok(_fence) => {
                        require_ended_codex_execution(host, &source, &proof.boot_id).map_err(
                            |failure| {
                                ProtocolError::new(
                                    ProtocolErrorCode::TerminalUnavailable,
                                    failure.to_string(),
                                    source.launch.provider == Provider::Codex,
                                )
                            },
                        )?;
                        true
                    }
                    Err(()) => false,
                }
        };
    if !closed {
        return Err(retryable_unavailable(
            "The old provider owner has no confirmed close receipt. Restore its original pane and close it before reopening; no replacement was started.",
        ));
    }
    // A changed boot proves the old owner is gone, not that the
    // recorded launch still selects the account home it ran under.
    if previous_boot && source.launch.provider == Provider::Claude {
        retained_resume::ensure_prior_boot_account_for_start(host, &source).map_err(setup_error)?;
    }
    // The old process is proved ended, as after a daemon stop: its
    // authority and unfinished runs end and its agent stays open, so
    // the successor's start can take the agent over.
    super::agent_execution::stopped(host, &ended).map_err(retryable_unavailable)?;
    let mut session = source;
    session.reset_owned_codex_listener();
    session.id = TerminalId::new();
    session.proof = None;
    session.terminal = None;
    // The old owner's close is proved, so the reopened conversation
    // takes over its lineage, unless another of its sessions runs. The
    // client starts it in a later request, which refuses it if its pane
    // has moved on (`pane_start::validate_known_allocation`).
    match resume_registry(host, origin) {
        Ok(registry) => {
            let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
            let live = |members: &[TerminalId]| {
                host.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .any_other_live(members, ended.id)
            };
            if let Some(origin) = origin.filter(|_| require_open) {
                store.prepare_open_pane_chat_successor(session.id, &ended, origin, live)
            } else {
                store.prepare_chat_successor(session.id, &ended, origin, live)
            }
            .map_err(retryable_unavailable)?;
        }
        Err(error) if origin.is_some() => return Err(error),
        Err(_) => {}
    }
    Ok(session)
}

pub(in crate::host) fn prepare_ordinary_pane_resume(
    host: &SharedHost,
    source: Session,
    pane: &crate::terminal_ipc::PaneResumeOrigin,
) -> Result<Session, ProtocolError> {
    prepare_resume(host, source, Some(pane), None, true)
}

fn prepare_resume_with_queue(
    host: &SharedHost,
    client: ClientId,
    source: Session,
    origin: Option<&crate::terminal_ipc::PaneResumeOrigin>,
) -> Result<ServerResponse, ProtocolError> {
    let id = source.id;
    let mut queued = None;
    let prepared = prepare_resume(host, source, origin, Some(&mut queued), false);
    let bytes = queued.as_ref().map(queue_transfer::encode).transpose()?;
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    let transfers = &mut state.exited_queue_transfers;
    transfers.remove(client);
    let queued = bytes
        .map(|bytes| transfers.begin(client, id, bytes, Instant::now()))
        .transpose()?;
    Ok(ServerResponse::ChatResumePreparedWithQueue {
        source: id,
        queued,
        prepared,
    })
}

fn queue_recipient_scope(
    host: &SharedHost,
    session: &Session,
) -> Result<Option<[u8; 32]>, ProtocolError> {
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    validate_proof(session.proof.as_ref(), state.proof())?;
    let Some(record) = state.chats.get(&session.id) else {
        return Ok(None);
    };
    if session.launch.provider != Provider::Claude
        || record.current_session() != *session
        || record.returning_terminal
        || !record.handle.is_ready()
        || record.handle.is_completed()
        || session.launch.session_id.is_none()
        || record.handle.confirmed_session_id() != session.launch.session_id
    {
        return Ok(None);
    }
    Ok(record
        .handle
        .launch_account_scope()
        .ok()
        .map(crate::account::scope::LaunchAccountScope::queue_fingerprint))
}

fn capture_exited_queue(handle: &Handle) -> Option<chat::ExitedQueue> {
    let messages = handle.exited_recovery_queue()?;
    Some(chat::ExitedQueue {
        messages,
        confirmed_session: handle.confirmed_session_id(),
        account_scope: handle
            .launch_account_scope()
            .ok()
            .map(crate::account::scope::LaunchAccountScope::queue_fingerprint),
    })
}

fn archive_completed_queue(
    host: &SharedHost,
    original: &Session,
    current: Session,
    execution: uuid::Uuid,
    handle: &Handle,
) -> Result<(), ProtocolError> {
    if handle.actor_identity().is_some() || handle.is_read_only_history() {
        return Ok(());
    }
    let archive = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        Arc::clone(&state.exited_queue_archive)
    };
    if archive.returned(execution) {
        return Ok(());
    }
    let Some(queue) = capture_exited_queue(handle).filter(|queue| !queue.messages.is_empty())
    else {
        return Ok(());
    };
    let bytes = queue_transfer::encode(&queue)?;
    let identity =
        chat::exited_queue_fingerprint(queue.messages.iter().map(|message| message.id.as_str()));
    archive.retain(original.clone(), current, execution, identity, &bytes)
}

fn completed_queue_owner(record: &Record, source: &Session, execution: Option<uuid::Uuid>) -> bool {
    execution.is_none_or(|instance| instance == record.execution_instance)
        && (&record.session == source || &record.current_session() == source)
        && record.handle.is_completed()
        && !record.handle.is_read_only_history()
        && !record.returning_terminal
        && !record.handle.is_close_only()
}

fn completed_queue_source(
    source: &Session,
    current: &HostSessionProof,
) -> Result<Option<ProtocolError>, ProtocolError> {
    match validate_proof(source.proof.as_ref(), current) {
        Ok(()) => Ok(None),
        Err(mismatch)
            if source
                .proof
                .as_ref()
                .is_some_and(|proof| proof.is_complete() && proof.boot_id == current.boot_id) =>
        {
            // A predecessor can name only the exact descriptor in a receipt.
            Ok(Some(mismatch))
        }
        Err(mismatch) => Err(mismatch),
    }
}

fn commit_completed_queue(
    host: &SharedHost,
    source: &Session,
    queue_ids: Vec<String>,
) -> Result<(), ProtocolError> {
    if queue_ids.is_empty() || queue_ids.len() > chat::QueuedMessage::LIMIT {
        return Err(error("The exact returned queue IDs are required"));
    }
    let identity = chat::exited_queue_fingerprint(queue_ids.iter().map(String::as_str));
    let (verified, archive) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let verified = completed_queue_source(source, state.proof())?
            .is_none()
            .then(|| state.chats.get(&source.id))
            .flatten()
            .filter(|record| completed_queue_owner(record, source, None))
            .map(|record| (record.execution_instance, record.handle.clone()));
        (verified, Arc::clone(&state.exited_queue_archive))
    };
    let resident = verified.filter(|(instance, handle)| {
        !archive.returned(*instance)
            && handle.exited_recovery_queue().is_some_and(|queue| {
                chat::exited_queue_fingerprint(queue.iter().map(|message| message.id.as_str()))
                    == identity
            })
    });
    if let Some((instance, handle)) = resident {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.chats.get(&source.id).is_some_and(|record| {
            completed_queue_owner(record, source, Some(instance))
                && record.handle.same_attachment(&handle)
        }) {
            // Order the resident mark with removal. The durable receipt is
            // unlinked outside HostState and serialized with publication.
            archive.mark_returned(instance);
        }
    }
    // A predecessor's acknowledgement is still idempotent after its exact
    // receipt has already been unlinked. It can never mark a resident owner.
    archive.commit(source, identity)
}

fn completed_queue_page(
    host: &SharedHost,
    client: ClientId,
    source: &Session,
    execution: Option<uuid::Uuid>,
) -> Result<Option<crate::terminal_ipc::ExitedQueuePage>, ProtocolError> {
    // Capture the finished worker while holding the host's exact ownership
    // and descriptor. A helper receipt may require I/O, so read it outside
    // HostState, then require the same owner before binding its bytes to us.
    let current = |record: &&Record| completed_queue_owner(record, source, execution);
    let (owner, archive, mismatch) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let mismatch = completed_queue_source(source, state.proof())?;
        let owner = mismatch
            .is_none()
            .then(|| state.chats.get(&source.id))
            .flatten();
        let resident = owner.filter(current);
        if resident.is_none()
            && execution.is_some_and(|execution| {
                owner.is_some_and(|record| record.execution_instance == execution)
            })
        {
            return Ok(None);
        }
        (
            resident.map(|record| (record.execution_instance, record.handle.clone())),
            Arc::clone(&state.exited_queue_archive),
            mismatch,
        )
    };
    // History names an exact descriptor without an execution. A replacement
    // may already own the pane ID, but the prior archived receipt still needs
    // to be returned before that ID can archive another receipt.
    let archived = if execution.is_none() || owner.is_none() {
        match archive.read(source, execution)? {
            queue_transfer::ReceiptLookup::Found(bytes) => Some(bytes),
            queue_transfer::ReceiptLookup::MissingExecution => None,
            queue_transfer::ReceiptLookup::MissingSource => {
                let stopped = if execution.is_none() && owner.is_none() {
                    crate::upgrade::floor::exited_queue(source)
                        .map_err(retryable_unavailable)?
                        .map(|queue| queue_transfer::encode(&queue))
                        .transpose()?
                } else {
                    None
                };
                if stopped.is_none()
                    && let Some(mismatch) = &mismatch
                {
                    return Err(mismatch.clone());
                }
                stopped
            }
        }
    } else {
        None
    };
    let (bytes, used_resident) = if let Some(bytes) = archived {
        (Some(bytes), None)
    } else if let Some((instance, handle)) = &owner
        && !archive.returned(*instance)
    {
        (
            capture_exited_queue(handle)
                .map(|queue| queue_transfer::encode(&queue))
                .transpose()?,
            Some((instance, handle)),
        )
    } else {
        (None, None)
    };
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    let same_source = match used_resident {
        Some((instance, handle)) => {
            state
                .chats
                .get(&source.id)
                .filter(current)
                .is_some_and(|record| {
                    record.execution_instance == *instance
                        && record.handle.same_attachment(handle)
                        && !archive.returned(*instance)
                })
        }
        None => {
            mismatch.is_some()
                || execution.is_none_or(|execution| {
                    state
                        .chats
                        .get(&source.id)
                        .is_none_or(|record| record.execution_instance != execution)
                })
        }
    };
    if state.shutting_down || !same_source {
        return Err(retryable_unavailable(
            "Native ownership changed while its exact queued input was loading",
        ));
    }
    state
        .exited_queue_transfers
        .begin(client, source.id, bytes, Instant::now())
        .map(Some)
}

fn retired_queue_attestation_page(
    host: &SharedHost,
    client: ClientId,
    source: &Session,
) -> Result<Option<crate::terminal_ipc::ExitedQueuePage>, ProtocolError> {
    {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        validate_proof(source.proof.as_ref(), state.proof())?;
        if state.chats.contains_key(&source.id)
            || !matches!(
                source.native_continuity,
                chat::NativeContinuity::RetainedClaudeActor { protocol: 2 }
            )
        {
            return Ok(None);
        }
    }
    let Some(queue) = retained_resume::confirmed_retired_queue(host, source)
        .map_err(|error| retryable_unavailable(error.to_string()))?
    else {
        return Ok(None);
    };
    let bytes = queue_transfer::encode(&queue)?;
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    validate_proof(source.proof.as_ref(), state.proof())?;
    if state.shutting_down || state.chats.contains_key(&source.id) {
        return Err(retryable_unavailable(
            "Native ownership changed while its retired queue evidence was loading",
        ));
    }
    state
        .exited_queue_transfers
        .begin(client, source.id, bytes, Instant::now())
        .map(Some)
}

fn prepare_client_resume(
    host: &SharedHost,
    client: ClientId,
    source: Session,
    pane: Option<&crate::terminal_ipc::PaneResumeOrigin>,
) -> Result<Session, ProtocolError> {
    let expects_parked = upgrade_resolution::expects_parked_prepare(
        &host.lock().unwrap_or_else(|p| p.into_inner()),
        client,
        &source,
    );
    if client != super::agent_execution::EXECUTION_CLIENT
        && let Some(session) = codex_reconnect::reopen_parked(host, &source, pane, false)?
    {
        // The exact stopped lookup and explicit preparation share a
        // connection. Give its next Attach the ordinary same-epoch path.
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state
            .chat_resolutions
            .remove(&client)
            .is_some_and(|attempt| attempt.is_history())
        {
            state.recheck_history_readers();
        }
        return Ok(session);
    }
    if expects_parked {
        return Err(retryable_unavailable(
            "The paused Codex conversation changed before it could reopen. Try connecting again.",
        ));
    }
    prepare_resume(host, source, pane, None, false)
}

fn process_inner(
    host: &SharedHost,
    client: ClientId,
    request: ClientRequest,
) -> Result<ServerResponse, ProtocolError> {
    match request {
        ClientRequest::ChatCapacityInspect => Ok(ServerResponse::ChatCapacity {
            capacity: capacity::status(host),
            persistence_warning: None,
        }),
        ClientRequest::ChatCapacitySet { limit } => {
            crate::native_chat_capacity::validate(limit).map_err(error)?;
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            let saved = crate::native_chat_capacity::save(limit).map_err(|failure| {
                unavailable(format!("Cannot persist native chat capacity: {failure}"))
            })?;
            state.native_chat_capacity = limit as usize;
            Ok(ServerResponse::ChatCapacity {
                capacity: capacity::status_from_state(&state),
                persistence_warning: saved.durability_warning,
            })
        }
        ClientRequest::ChatReleaseInspect { chat_id } => Ok(ServerResponse::ChatReleaseInspected {
            inspection: capacity::inspect(host, chat_id)?,
        }),
        ClientRequest::ChatRelease { proof, dry_run } => Ok(ServerResponse::ChatReleased {
            inspection: capacity::release(host, &proof, dry_run)?,
            dry_run,
        }),
        ClientRequest::ChatPrepareResume { source } => {
            let session = prepare_client_resume(host, client, source, None)?;
            Ok(ServerResponse::ChatResumePrepared { session })
        }
        ClientRequest::ChatPrepareResumeWithQueue { source } => {
            prepare_resume_with_queue(host, client, source, None)
        }
        ClientRequest::ChatPreparePaneResume {
            origin,
            source,
            with_queue,
        } => {
            if with_queue {
                return prepare_resume_with_queue(host, client, source, Some(&origin));
            }
            let session = prepare_client_resume(host, client, source, Some(&origin))?;
            Ok(ServerResponse::ChatResumePrepared { session })
        }
        ClientRequest::ChatReplaceLocalDraft {
            registry,
            card,
            source,
        } => pane_start::replace_local_draft(host, registry, card, &source)
            .map(ServerResponse::ChatLocalDraftReplaced),
        ClientRequest::ChatCommitExitedQueue { source, queue_ids } => {
            commit_completed_queue(host, &source, queue_ids)?;
            Ok(ServerResponse::Accepted)
        }
        ClientRequest::ChatReadExitedQueue { source, execution } => {
            let queued = completed_queue_page(host, client, &source, execution)?;
            Ok(ServerResponse::ChatExitedQueue {
                source: source.id,
                queued,
            })
        }
        ClientRequest::ChatReadRetiredQueueAttestation { source } => {
            let queued = retired_queue_attestation_page(host, client, &source)?;
            Ok(ServerResponse::ChatExitedQueue {
                source: source.id,
                queued,
            })
        }
        ClientRequest::ChatReadExitedQueuePage {
            source,
            receipt,
            offset,
        } => {
            let page = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .exited_queue_transfers
                .read(client, source, receipt, offset, Instant::now())?;
            Ok(ServerResponse::ChatExitedQueuePage { source, page })
        }
        ClientRequest::ChatQueueRecipientScope { session } => {
            Ok(ServerResponse::ChatQueueRecipientScope {
                source: session.id,
                account_scope: queue_recipient_scope(host, &session)?,
            })
        }
        ClientRequest::ChatRecoverAccount {
            source,
            replacement,
            idle_generation,
            execution_environment,
        } => recover_account(
            host,
            client,
            source,
            replacement,
            idle_generation,
            execution_environment,
        ),
        ClientRequest::ChatResumeDirect {
            source,
            execution_environment,
        } => {
            // A window and the next managed prompt can target the same
            // parked Codex actor. The managed path already takes this gate.
            let start = if source.launch.provider == Provider::Codex
                && client != super::agent_execution::EXECUTION_CLIENT
            {
                codex_reconnect::binding(host, source.id)?
                    .map(|(_, agent)| super::agent_execution::start_gate(host, agent.id))
            } else {
                None
            };
            let _start = start
                .as_ref()
                .map(|gate| gate.lock().unwrap_or_else(|p| p.into_inner()));
            resume_direct(
                host,
                client,
                source,
                execution_environment,
                (client != super::agent_execution::EXECUTION_CLIENT).then_some(&Origin::User),
                None,
            )
        }
        ClientRequest::ChatPreview { session, source } => preview(host, session, source),
        ClientRequest::ChatCandidates { session, source } => candidates(host, session, source),
        ClientRequest::ChatStartSelected {
            session,
            source,
            token,
        } => {
            let selection = {
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                validate_proof(Some(&source), state.proof())?;
                let matched = state
                    .chat_bindings
                    .get(&session.id)
                    .is_some_and(|binding| binding.preview.token == token);
                // Consume the preview only for its own token: a mismatched
                // request must leave the pending selection intact for the client
                // that owns it.
                matched
                    .then(|| state.chat_bindings.remove(&session.id))
                    .flatten()
                    .ok_or_else(|| {
                        error(
                            "This selection has no matching preview; preview the conversation again",
                        )
                    })?
            };
            start(
                host,
                client,
                client_session(host, session),
                Some(source),
                false,
                Some(selection),
                Default::default(),
            )
        }
        ClientRequest::ChatList => {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            Ok(ServerResponse::ChatListed {
                sessions: chat_list_inventory(&state),
            })
        }
        ClientRequest::ChatListPage { receipt, offset } => {
            inventory::read(host, client, receipt, offset)
        }
        ClientRequest::ChatStartInPane {
            pane,
            session,
            execution_environment,
        } => start_with_execution(
            host,
            client,
            client_session(host, session),
            None,
            false,
            None,
            execution_environment,
            None,
            None,
            Some(pane),
        ),
        ClientRequest::ChatStart {
            session,
            source,
            terminate_source,
            execution_environment,
        } => {
            let session = normalize_start_session(host, session)?;
            let id = session.id;
            let response = start(
                host,
                client,
                session,
                source,
                terminate_source,
                None,
                execution_environment,
            )?;
            // A resumed conversation keeps the agent its stopped predecessor
            // bound: its row, pane and channel move to the running successor.
            // The provider already runs, so a refusal leaves the agent with
            // the ended process (still closable) rather than failing the start.
            let started = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .chats
                .get(&id)
                .map(|record| record.session.clone());
            if let Some(started) = started {
                super::agent_execution::follow_restart(host, &started);
            }
            Ok(response)
        }
        ClientRequest::ChatAttach { session } => {
            if let Some(response) = upgrade_resolution::attach(host, client, &session)? {
                return Ok(response);
            }
            let cleanup = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                validate_proof(session.proof.as_ref(), state.proof())?;
                state
                    .chats
                    .get(&session.id)
                    .is_some_and(|record| record.handle.is_close_only())
            };
            if cleanup {
                retained_actor::recover_cleanup_attachment_for_start(host, &session)
                    .map_err(setup_error)?;
            }
            let missing = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                validate_proof(session.proof.as_ref(), state.proof())?;
                !state.chats.contains_key(&session.id)
                    && !state.chat_handoffs.contains_key(&session.id)
            };
            if missing && !floor_history::recover_attachment(host, &session).map_err(unavailable)? {
                if let Some(response) =
                    capacity::restore_automation_history(host, client, &session)?
                {
                    return Ok(response);
                }
                return capacity::restore_saved_history(host, client, session);
            }
            // A live actor remains attachable after account removal. A stopped
            // actor cannot resume with that home, so expose the same recovery
            // choice without creating a replacement process.
            let stopped_launch = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                validate_proof(session.proof.as_ref(), state.proof())?;
                if state.chat_spawning.contains_key(&session.id) {
                    return Err(retryable_unavailable(
                        "Native chat ownership is changing; retry its normal attach after the transition finishes",
                    ));
                }
                state
                    .chats
                    .get(&session.id)
                    .filter(|record| record.handle.is_completed())
                    .map(|record| record.session.launch.clone())
            };
            if let Some(launch) = stopped_launch {
                check_launch_account(&launch)?;
            }
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            validate_proof(session.proof.as_ref(), state.proof())?;
            if state.chat_spawning.contains_key(&session.id) {
                return Err(retryable_unavailable(
                    "Native chat ownership is changing; retry its normal attach after the transition finishes",
                ));
            }
            if let Some(receipt) = state.chat_handoffs.get_mut(&session.id) {
                receipt.validate_source(&session)?;
                receipt.subscribers.entry(client).or_insert(false);
                return Ok(ServerResponse::ChatAttached {
                    session: receipt.source.clone(),
                    snapshot: receipt.snapshot(),
                });
            }
            let record = state.chats.get_mut(&session.id).ok_or_else(|| {
                unavailable("Exact native chat not found; no replacement process was spawned")
            })?;
            let actual_id = record.handle.session_id();
            if record.session.launch.provider != session.launch.provider
                || record.session.launch.recipe != session.launch.recipe
                || (session.launch.session_id.is_some() && session.launch.session_id != actual_id)
            {
                return Err(error(
                    "Native chat recovery identity does not match the hosted conversation",
                ));
            }
            let attachment = record.subscribe(client);
            drop(state);
            let response =
                current_session_snapshot(host, attachment.0, attachment.1, attachment.2)?;
            if let ServerResponse::ChatAttached {
                session: attached, ..
            } = &response
            {
                announce_exited_queues_after_attach(host, client, &session, attached, attachment.2);
            }
            Ok(response)
        }
        ClientRequest::ChatDetach { chat_id } => {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(receipt) = state.chat_handoffs.get_mut(&chat_id) {
                receipt.require_attached(client)?;
                receipt.detach(client);
                return Ok(ServerResponse::Detached);
            }
            let record = attached_mut(&mut state, client, chat_id)?;
            if record.detach(client) {
                state.recheck_history_readers();
            }
            let released = state
                .held_followups
                .get_mut(&chat_id)
                .is_some_and(|holders| holders.remove(&client));
            if state
                .held_followups
                .get(&chat_id)
                .is_some_and(std::collections::BTreeSet::is_empty)
            {
                state.held_followups.remove(&chat_id);
            }
            drop(state);
            // A message waiting behind what this window held may go now.
            if released {
                super::agent_execution::mailbox::wake(host);
            }
            Ok(ServerResponse::Detached)
        }
        ClientRequest::ChatCommand { chat_id, command } => {
            chat_command(host, client, chat_id, command, None, None)
        }
        ClientRequest::ChatDeliver {
            chat_id,
            command,
            delivery,
        } => chat_command(host, client, chat_id, command, Some(delivery), None),
        ClientRequest::ChatAcknowledge { chat_id, epoch } => {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            // An attached terminal can explicitly acknowledge its conversation.
            // Output rearm during reconnect uses a separate request.
            if state.attached_terminal_conversation(client, chat_id) {
                drop(state);
                super::notifications::acknowledge_predecessors(host, chat_id);
                return Ok(ServerResponse::Accepted);
            }
            if let Some(receipt) = state.chat_handoffs.get(&chat_id) {
                receipt.require_attached(client)?;
                return Ok(ServerResponse::Accepted);
            }
            let record = attached_mut(&mut state, client, chat_id)?;
            let observation = record.observations.entry(client).or_default();
            if epoch <= observation.epoch {
                return Ok(ServerResponse::Accepted);
            }
            observation.acknowledge(epoch, record.handle.observe_next_update());
            drop(state);
            super::notifications::acknowledge_predecessors(host, chat_id);
            Ok(ServerResponse::Accepted)
        }
        ClientRequest::ChatVisibility { chat_id, visible } => {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(receipt) = state.chat_handoffs.get_mut(&chat_id) {
                receipt.require_attached(client)?;
                receipt.subscribers.insert(client, visible);
                return Ok(ServerResponse::Accepted);
            }
            let record = attached_mut(&mut state, client, chat_id)?;
            let previous = record.subscribers.insert(client, visible);
            if previous != Some(visible) && !visible {
                record.handle.observe_next_update();
            }
            record
                .handle
                .set_visible(record.subscribers.values().any(|visible| *visible));
            drop(state);
            if visible {
                changed(&Arc::downgrade(host), chat_id, Update::Presentation);
            }
            Ok(ServerResponse::Accepted)
        }
        ClientRequest::ChatHoldsFollowups { chat_id, held } => {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(receipt) = state.chat_handoffs.get(&chat_id) {
                receipt.require_attached(client)?;
                return Ok(ServerResponse::Accepted);
            }
            attached_mut(&mut state, client, chat_id)?;
            let holders = state.held_followups.entry(chat_id).or_default();
            let changed = if held {
                holders.insert(client)
            } else {
                holders.remove(&client)
            };
            if holders.is_empty() {
                state.held_followups.remove(&chat_id);
            }
            drop(state);
            // A message waiting behind them may go now.
            if changed && !held {
                super::agent_execution::mailbox::wake(host);
            }
            Ok(ServerResponse::Accepted)
        }
        ClientRequest::ChatRead {
            chat_id,
            after_generation,
        } => read_presentation(host, client, chat_id, after_generation, None)?
            .decode()
            .map_err(unavailable),
        ClientRequest::ChatReturnTerminal { chat_id } => {
            super::account_lifecycle::ensure_idle(host)?;
            let (owners, closing) = {
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                if state.shutting_down {
                    return Err(unavailable("Daemon is shutting down"));
                }
                if let Some(receipt) = state.chat_handoffs.get_mut(&chat_id) {
                    receipt.require_attached(client)?;
                    receipt.reissue(Instant::now());
                    return Ok(ServerResponse::ChatTerminal {
                        chat_id,
                        session: receipt.terminal.clone(),
                        snapshot: receipt.snapshot(),
                    });
                }
                if state.chat_handoffs.len() >= 1024 {
                    return Err(unavailable(
                        "Too many unacknowledged terminal handoffs; save existing replacements before converting another chat",
                    ));
                }
                let record = attached(&state, client, chat_id)?;
                if state
                    .direct_chat_resumes
                    .get(&chat_id)
                    .is_some_and(|resume| {
                        resume.permission_mode.is_some()
                            && resume.execution
                                == ResumeExecution::Stopped(record.execution_instance)
                    })
                {
                    return Err(terminal_handoff_source_closed(
                        record.session.launch.provider,
                    ));
                }
                let owners = paired_close::Owners::capture(&state, record)?;
                let closing =
                    capacity::Reservation::closing(host, &mut state, &owners.target.source)?;
                (owners, closing)
            };
            let handle = owners.target.handle.clone();
            let mut session = owners.target.source.clone();
            owners.require_current(host, &closing)?;
            session.launch.session_id = handle.confirmed_session_id();
            let snapshot = handle.snapshot(None).ok_or_else(|| {
                unavailable("Exact native snapshot is unavailable; no replacement was started")
            })?;
            let recipe = session
                .launch
                .terminal_recipe_with_permission_mode(snapshot.permission_mode.as_deref())
                .map_err(unavailable)?;
            let execution_environment = handle.execution_environment();
            let permissions_checked =
                check_antigravity_terminal_permissions(&recipe, &execution_environment)
                    .map_err(unavailable)?;
            if session.launch.provider == Provider::Codex
                && (session.terminal.is_some()
                    || session
                        .launch
                        .recipe
                        .arguments
                        .iter()
                        .any(|arg| arg == "--remote" || arg.starts_with("--remote=")))
            {
                return codex_terminal_view(host, client, owners, &closing, session, recipe, true);
            }
            if session.launch.provider == Provider::Codex && session.terminal.is_some() {
                return Err(error(
                    "A shared Codex source must be reattached, not replaced",
                ));
            }
            // Keep the admitted directory through teardown and pass it to
            // the terminal holder that will start the replacement provider.
            let registry = super::agent_execution::registry(host).ok();
            let (pane, directory) = if let Some(registry) = &registry {
                let pane = registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .chat_handoff_pane(chat_id)
                    .ok()
                    .flatten();
                let directory = super::agent_execution::working_directory::for_launch(
                    registry,
                    session.id,
                    &recipe.working_directory,
                )
                .map_err(unavailable)?
                .map(|opened| (registry.clone(), opened));
                (pane, directory)
            } else {
                (None, None)
            };
            let terminal_id = crate::model::TerminalId::new();
            let mut terminal = crate::model::TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id: terminal_id,
                launch: recipe.clone(),
                continuity: crate::model::TerminalContinuity::RelaunchAvailable {
                    recipe,
                    last_exit: None,
                },
                resume_hint: None,
                transcript_path: session
                    .terminal
                    .as_ref()
                    .and_then(|source| source.transcript_path.clone()),
            };
            // Retain the actor and its execution-only environment until spawn
            // succeeds, so a failed replacement can be retried without falling
            // back to the daemon's credentials or losing the exact identity.
            {
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                owners.require_locked(&state, &closing)?;
                if handle.confirmed_session_id() != session.launch.session_id {
                    return Err(unavailable(
                        "Provider identity changed before shutdown; retry the exact terminal handoff",
                    ));
                }
                let record = state
                    .chats
                    .get_mut(&chat_id)
                    .expect("validated exact attachment");
                record.returning_terminal = true;
                record.completion_observed = false;
                state.inventory_changed();
            }
            // Closing interrupts active work and waits for confirmed teardown.
            // Never start a second writer before teardown has been proved.
            let detached = super::agent_execution::detached_work_on_close(host, chat_id);
            owners.close(host, &closing, Some(detached))?;
            let snapshot = handle.snapshot(None).ok_or_else(|| {
                unavailable(
                    "Exact native final snapshot is unavailable; retirement remains unconfirmed",
                )
            })?;
            if snapshot.session_id != session.launch.session_id {
                return Err(unavailable(
                    "Provider identity changed during shutdown; retry the exact terminal handoff",
                ));
            }
            super::agent_execution::stopped(host, &session).map_err(unavailable)?;
            // Autonomous policy changes can arrive while the native writer
            // shuts down. The final confirmed snapshot wins over launch flags.
            let recipe = match session
                .launch
                .terminal_recipe_with_permission_mode(snapshot.permission_mode.as_deref())
                .and_then(|recipe| {
                    if !permissions_checked {
                        check_antigravity_terminal_permissions(&recipe, &execution_environment)?;
                    }
                    Ok(recipe)
                }) {
                Ok(recipe) => recipe,
                Err(reason) => {
                    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                    owners.require_locked(&state, &closing)?;
                    let record = state.chats.get_mut(&chat_id).expect("checked actor");
                    record.returning_terminal = false;
                    let resume = snapshot
                        .permission_mode
                        .as_ref()
                        .filter(|mode| {
                            ((session.launch.provider == Provider::Muse
                                && mode.as_str() == "dontAsk")
                                || (session.launch.provider == Provider::Antigravity
                                    && Provider::Antigravity
                                        .permission_modes()
                                        .contains(&mode.as_str())))
                                && session.launch.session_id.is_some()
                                && record.handle.is_completed()
                                && record.handle.actor_identity().is_none()
                                && record.handle.launch_account_scope().is_ok()
                        })
                        .map(|mode| DirectResume {
                            source: record.current_session(),
                            execution: ResumeExecution::Stopped(owners.target.instance),
                            permission_mode: Some(mode.clone()),
                            login_refusal: false,
                            parked_settings: None,
                            pane: None,
                        });
                    let can_resume = resume.is_some();
                    if let Some(resume) = resume {
                        state.direct_chat_resumes.insert(chat_id, resume);
                    }
                    state.inventory_changed();
                    drop(state);
                    changed_owned(
                        &Arc::downgrade(host),
                        chat_id,
                        owners.target.instance,
                        Update::Observed {
                            generation: snapshot.generation,
                        },
                    );
                    return Err(if can_resume {
                        terminal_handoff_source_closed(session.launch.provider)
                    } else {
                        unavailable(format!("{reason} The chat stopped during the switch."))
                    });
                }
            };
            if directory.is_some() && recipe.working_directory != terminal.launch.working_directory
            {
                return Err(unavailable(
                    "The terminal resume directory changed during handoff; retry the exact handoff",
                ));
            }
            terminal.launch = recipe.clone();
            terminal.continuity = crate::model::TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            };
            {
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                owners.require_locked(&state, &closing)?;
                state.recovery_independence.extend(chat_id, terminal_id);
                // The terminal resumes this chat's conversation under its
                // claim, which refuses any other's (see
                // `reserve_spawn_for_view_reserved`).
                state.handoff_terminals.insert(terminal_id, chat_id);
            }
            struct HandingOff<'a>(&'a SharedHost, TerminalId);
            impl Drop for HandingOff<'_> {
                fn drop(&mut self) {
                    self.0
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .handoff_terminals
                        .remove(&self.1);
                }
            }
            let _handing_off = HandingOff(host, terminal_id);
            // Teardown is proved, so the terminal takes over the chat's lineage
            // and whatever agents it started, unless another of its sessions runs.
            // Its pane sees it starting until its spawn below is resident.
            owners.require_current(host, &closing)?;
            let _succession = if let Some(registry) = &registry {
                let succession = registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .succeed(
                        terminal_id,
                        chat_id,
                        session
                            .terminal
                            .as_ref()
                            .and_then(|terminal| terminal.recovery_origin),
                        |members| {
                            host.lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .any_other_live(members, chat_id)
                        },
                    )
                    .map_err(unavailable)?;
                Some(succession)
            } else {
                None
            };
            owners.require_current(host, &closing)?;
            let (descriptor, replacement_worker) = super::state::spawn_handoff_terminal(
                host,
                client,
                terminal,
                crate::terminal_ipc::TerminalSpawnOptions {
                    initially_visible: false,
                    ..Default::default()
                },
                execution_environment,
                directory,
            )?;
            let publication = (|| {
                // The agent's handoff is written under the host lock.
                let mut store = registry
                    .as_deref()
                    .map(super::model::Registry::lock_for_host_writes);
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                owners.require_locked(&state, &closing)?;
                if !state.terminals.get(&terminal_id).is_some_and(|current| {
                    current.handle.same_worker(&replacement_worker)
                        && matches_paired_terminal(
                            &current.session,
                            &descriptor.session,
                            state.proof(),
                        )
                }) {
                    return Err(unavailable(
                        "The replacement terminal changed before handoff publication",
                    ));
                }
                let managed_changed = if let Some(store) = &mut store {
                    store
                        .handoff_agent_session(
                            &HostedSession::Chat(session.clone()),
                            &HostedSession::Terminal(descriptor.session.clone()),
                        )
                        .map_err(unavailable)?
                } else {
                    false
                };
                let old_pair = owners.remove_pair(&mut state, &closing)?;
                let mut record = state
                    .remove_chat(chat_id)
                    .expect("validated exact attachment");
                let receipt = TerminalHandoff {
                    pane,
                    ..TerminalHandoff::new(
                        session,
                        descriptor.session.clone(),
                        snapshot.generation,
                        std::mem::take(&mut record.subscribers),
                        Instant::now() + ACKNOWLEDGEMENT_GRACE,
                    )
                };
                state
                    .terminals
                    .get_mut(&terminal_id)
                    .expect("validated replacement")
                    .chat_handoff = receipt.terminal_origin();
                state.chat_handoffs.insert(chat_id, receipt);
                state.inventory_changed();
                Ok((record, old_pair, managed_changed))
            })();
            match publication {
                Ok((record, old_pair, managed_changed)) => {
                    drop((record, old_pair));
                    if let Some(registry) = &registry
                        && managed_changed
                    {
                        super::agent_execution::announce(host, registry);
                    }
                }
                Err(error) => {
                    // Retire only the worker returned by this spawn. A reused
                    // terminal ID cannot authorize removing its replacement.
                    let proof = host
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .proof()
                        .clone();
                    if replacement_worker.holder_identity().is_some() {
                        replacement_worker
                            .close_with_receipt(&descriptor.session, &proof)
                            .map_err(|cleanup| {
                                unavailable(format!(
                                    "{} Replacement cleanup is unconfirmed: {cleanup}",
                                    error.message
                                ))
                            })?;
                    } else {
                        replacement_worker.shutdown().map_err(|cleanup| {
                            unavailable(format!(
                                "{} Replacement cleanup is unconfirmed: {cleanup}",
                                error.message
                            ))
                        })?;
                    }
                    let orphan = {
                        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                        if state.terminals.get(&terminal_id).is_some_and(|current| {
                            current.handle.same_worker(&replacement_worker)
                                && matches_paired_terminal(
                                    &current.session,
                                    &descriptor.session,
                                    state.proof(),
                                )
                        }) {
                            state.retire_terminal(terminal_id)
                        } else {
                            None
                        }
                    };
                    drop(orphan);
                    return Err(error);
                }
            }
            Ok(ServerResponse::ChatTerminal {
                chat_id,
                session: descriptor.session,
                snapshot,
            })
        }
        ClientRequest::VerifyChatTerminalHandoff {
            card,
            source,
            terminal,
        } => {
            let verified = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                let origin = Some((card, source));
                let matches = |actual: &crate::model::TerminalSession| {
                    matches_paired_terminal(actual, &terminal, state.proof())
                };
                state
                    .terminals
                    .get(&terminal.id)
                    .is_some_and(|replacement| {
                        replacement.chat_handoff == origin && matches(&replacement.session)
                    })
                    || state.chat_handoffs.get(&source).is_some_and(|receipt| {
                        receipt.terminal_origin() == origin && matches(&receipt.terminal)
                    })
            };
            if verified
                && super::agent_execution::registry(host)
                    .map_err(unavailable)?
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .pane_still_matches_chat_handoff(card, source, terminal.id)
                    .map_err(unavailable)?
            {
                Ok(ServerResponse::Accepted)
            } else {
                Err(unavailable(
                    "No retained handoff matches this pane and terminal replacement",
                ))
            }
        }
        ClientRequest::ChatCommitTerminal { terminal_id } => {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            // The authenticated envelope pins this receipt to the saved host.
            // Terminal retirement cannot invalidate a durable commit or its retry.
            // The GUI must flush replacement of all of its source references first.
            let source_id = state
                .chat_handoffs
                .iter()
                .find_map(|(&id, receipt)| (receipt.terminal.id == terminal_id).then_some(id));
            if let Some(source_id) = source_id {
                state.chat_handoffs.remove(&source_id);
                state.inventory_changed();
            }
            Ok(ServerResponse::Accepted)
        }
        ClientRequest::ChatClose { chat_id } => {
            let target = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                CloseTarget::capture(&state, attached(&state, client, chat_id)?)?
            };
            let closed = close_captured(host, target)?;
            // What the reader closes for good takes its schedule with it.
            super::schedules::closed(host, chat_id);
            Ok(closed)
        }
        _ => Err(error("Not a native chat request")),
    }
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

    pub(super) fn authorizes(&self, state: &HostState, terminal_id: TerminalId) -> bool {
        match &self.kind {
            TerminalViewKind::Codex { owners, closing } => {
                owners.target.source.id == terminal_id
                    && owners.require_locked(state, closing).is_ok()
                    && state.chats.get(&terminal_id).is_some_and(|record| {
                        record.returning_terminal
                            && record.session.launch.provider == Provider::Codex
                            && record.session.terminal.is_none()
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
    fn capture(state: &HostState, record: &Record) -> Result<Self, ProtocolError> {
        if state.shutting_down || state.chat_handoffs.contains_key(&record.session.id) {
            return Err(unavailable(
                "Native ownership is shutting down or returning to terminal",
            ));
        }
        if record.handle.is_close_only() {
            return Err(unavailable(
                "This exact retained actor is reserved for cleanup",
            ));
        }
        Ok(Self::from_record(record))
    }

    fn from_record(record: &Record) -> Self {
        Self {
            source: record.session.clone(),
            handle: record.handle.clone(),
            instance: record.execution_instance,
            only_subscriber: None,
        }
    }

    pub(super) fn for_execution(
        state: &HostState,
        record: &Record,
        expected: &Session,
    ) -> Result<Self, ProtocolError> {
        if !crate::agent_execution::same_chat_process(&record.session, expected) {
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
            .filter(|record| record.execution_instance == instance)
            .ok_or_else(|| unavailable("The conversation's cleanup owner changed"))?;
        Self::for_execution(&state, record, session)
    }

    fn replaces_completed(&self, record: &Record) -> bool {
        record.handle.is_completed()
            && record.handle.actor_identity().is_none()
            && !record.handle.is_read_only_history()
            && self.matches(record)
    }

    fn matches(&self, record: &Record) -> bool {
        record.session == self.source
            && record.execution_instance == self.instance
            && record.handle.same_attachment(&self.handle)
            && self
                .only_subscriber
                .is_none_or(|client| record.subscribers.keys().all(|owner| *owner == client))
    }

    fn require_current(&self, host: &SharedHost) -> Result<(), ProtocolError> {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down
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
            .filter(|record| record.handle.same_attachment(handle))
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
    if handle.actor_identity().is_none() {
        // A completed local worker can still own a detached Codex app-server
        // after transport loss. Join and close its exact owner as ChatClose
        // does before publishing a stop or releasing capacity.
        handle.decide_detached_work(super::agent_execution::detached_work_on_close(
            host, source.id,
        ));
        handle.close_for_resume()?;
        if has_native_owner(&target.source).map_err(|error| error.message)? {
            return Err("The automation's native owner has not confirmed its stop".into());
        }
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
    // A retained reducer can answer reads from its captured final snapshot
    // after its proved retirement releases the helper and provider.
    retained_actor::finish_close(host, handle, &target.source)?;
    if agent.spec.surface == crate::agent_execution::Surface::Chat
        && !source.launch.provider.keeps_history_by_session_id()
    {
        let snapshot = handle
            .snapshot(None)
            .ok_or("The automation's stopped transcript is unavailable")?;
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
                && crate::agent_execution::same_chat_process(&record.session, source))
                || (record.handle.is_read_only_history()
                    && record.session.is_saved_history_projection_of(source))
            {
                remove_closed_chat(&mut state, source.id)
            } else {
                None
            }
        })
        .collect()
}

fn remove_closed_chat(state: &mut HostState, chat_id: TerminalId) -> Option<Record> {
    state.inventory_changed();
    let record = state.remove_chat(chat_id);
    if let Some(notifications) = &state.notifications {
        notifications.retire(chat_id);
    }
    record
}

pub(super) fn close_captured(
    host: &SharedHost,
    target: CloseTarget,
) -> Result<ServerResponse, ProtocolError> {
    close_captured_with_startup(host, target, None)
}

fn close_captured_with_startup(
    host: &SharedHost,
    target: CloseTarget,
    mut startup: Option<capacity::Reservation>,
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
    if let Err(error) = handle.close_for_resume() {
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
    let snapshot = handle.snapshot(None).ok_or_else(|| {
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
                removal.source == record.session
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
        let retained = issued_pair.map_or(&record.session, |removal| {
            // A previous retained-close request may already have matched and
            // reserved the hosted launch descriptor. Settle that same retry.
            pending
                .map(native_cleanup::NativeClose::source)
                .filter(|source| **source == removal.source)
                .unwrap_or(&removal.current)
        });
        (
            record.current_session(),
            retained.clone(),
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
            .and_then(|record| record.session.terminal.as_ref())
            .filter(|terminal| terminal.id == chat_id);
        match paired.and_then(|source| {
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
        let _ = return_listener_allocation(&record.session);
        super::agent_execution::retired(host, &record.session).map_err(unavailable)?;
    }
    drop(record);
    if let Some(retained_actor::ClosedStartup { startup, .. }) = local_startup {
        retained_actor::forget_startup(host, &startup.source, &startup.context);
    }
    super::state::retire_recovered_upgrade_chat(host, chat_id);
    Ok(ServerResponse::ChatClosed { chat_id, snapshot })
}

pub(super) fn resolve_upgrade(
    host: &SharedHost,
    source: &Session,
) -> Result<Session, ProtocolError> {
    let (sources, evidence, session, history) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&source.id).ok_or_else(|| unavailable(
            state.native_adoption_failures.get(source).unwrap_or(
                "The exact upgraded provider is unavailable. Its recovery evidence was retained; reopen this conversation from the provider's saved sessions."
            )))?;
        if !record.handle.owns_work() && !record.handle.is_read_only_history() {
            return Err(unavailable(
                "Restored native provider has closed; no writer was restarted",
            ));
        }
        let session = record.current_session();
        (
            state.upgrade_chats.get(&source.id).cloned(),
            state.upgrade_evidence.clone(),
            session,
            record.handle.is_read_only_history(),
        )
    };
    if history {
        // The window may know the original canonical source or a previous
        // daemon's read-only projection. Prove either against the same saved
        // pane before resolving the current reader.
        let mut projected = source.clone();
        projected.proof = session.proof.clone();
        projected.native_continuity = chat::NativeContinuity::ReconnectOnly;
        if projected == session
            && let Ok(registry) = super::agent_execution::registry(host)
            && registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .stopped_automation_history(source)
                .map_err(retryable_unavailable)?
        {
            return Ok(session);
        }
    }
    if sources.as_ref().is_some_and(|sources| {
        sources.iter().any(|previous| {
            previous
                .launch
                .session_id
                .as_ref()
                .is_none_or(|id| session.launch.session_id.as_ref() == Some(id))
                && crate::upgrade::handoff::issued_chat_source_matches(previous, source)
        })
    }) {
        return Ok(session);
    }
    // An unvisited pane can predate the current in-memory checkpoint's aliases.
    // Completed durable evidence remains authoritative only for this exact live
    // replacement, even when the RAM map already contains newer source proofs.
    if let Some(evidence) = evidence
        && evidence
            .recovered_sources(source, &session)
            .map_err(unavailable)?
            .is_some()
    {
        return Ok(session);
    }
    Err(error(
        "Native upgrade source does not match the exact former daemon conversation",
    ))
}

pub(super) fn paired_upgrade_recipe(
    selected: &crate::model::agent_recovery::AgentProcess,
    current: &crate::model::agent_recovery::AgentProcess,
    launch: &chat::Launch,
    confirmed_id: Option<&str>,
) -> Result<crate::model::LaunchRecipe, String> {
    if selected != current
        || current.provider != Provider::Codex
        || launch.provider != Provider::Codex
        || confirmed_id.is_none()
        || confirmed_id != launch.session_id.as_deref()
    {
        return Err("The confirmed Codex source or conversation changed before upgrade".into());
    }
    let recipe = crate::model::agent_recovery::bind_session(
        &current.recovery,
        confirmed_id.expect("checked identity"),
    )
    .ok_or("The confirmed Codex source no longer has a safe exact resume recipe")?;
    if launch.terminal_recipe().as_ref() != Some(&recipe) {
        return Err("The confirmed Codex source account or launch changed before upgrade".into());
    }
    Ok(recipe)
}

fn restore_selection(
    handle: &crate::terminal::TerminalHandle,
    launch: &chat::Launch,
    deadline: Instant,
) -> Result<PendingBinding, String> {
    let expected = launch
        .terminal_recipe()
        .ok_or("Restored Codex conversation has no exact recipe")?;
    let id = launch
        .session_id
        .as_deref()
        .ok_or("Missing restored Codex thread")?;
    loop {
        // Restore runs before the listener is bound, so a termination request is
        // observable only through this atomic; a rebuild stop must not have to
        // wait out the readiness deadline.
        if crate::daemon::termination_requested() {
            return Err("daemon termination was requested during upgrade restore".into());
        }
        if handle.is_completed() {
            return Err("Restored Codex CLI exited before loading its exact thread".into());
        }
        if Instant::now() >= deadline {
            return Err(
                "Restored Codex CLI did not load its exact thread within 30 seconds".into(),
            );
        }
        // Launchers can briefly expose no native child, and a running child
        // need not have loaded its shared thread yet. Neither is readiness.
        if let Some(process) = handle.observe_agent_process()
            && process.provider == Provider::Codex
            && crate::model::agent_recovery::resume_recipe(&process.recovery).as_ref()
                == Some(&expected)
            && let Ok((title, working_directory)) =
                crate::agent::observe::codex_preview(&process.recovery, id)
            && handle.observe_agent_process().as_ref() == Some(&process)
            && Instant::now() < deadline
        {
            return Ok(PendingBinding {
                preview: chat::BindingPreview {
                    token: uuid::Uuid::new_v4().to_string(),
                    session_id: id.to_owned(),
                    title,
                    working_directory,
                },
                process,
                expires: deadline,
            });
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// The environment a conversation started without a proven source runs with:
/// the daemon's native configuration, then configuration the user selected,
/// then the recipe's own environment, each taking precedence over the last.
fn sourceless_environment(
    daemon: BTreeMap<String, String>,
    selected: BTreeMap<String, String>,
    recipe: BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut environment = daemon;
    environment.extend(selected);
    environment.extend(recipe);
    environment
}

/// Gives a conversation the graphical session current as it starts, which a
/// resumed one's recorded environment predates. The client's own variables
/// come first, then, for a daemon started at boot, the user manager's
/// (`session`), as its terminals take them, then the daemon's own; one none of
/// them has is not passed on from the recorded environment. A variable the
/// recipe sets or unsets is the recipe's. A conversation started from a terminal keeps that
/// terminal's instead, so this is not applied to one.
///
/// Only at the launch itself: the user manager may take a deadline to answer,
/// and the other callers of [`prepare_native_process_launch`] hold the host
/// lock or need only the account.
fn take_current_session(
    process: &mut crate::model::LaunchRecipe,
    recipe: &crate::model::LaunchRecipe,
    selected: &BTreeMap<String, String>,
    session: Vec<(String, String)>,
    daemon: &BTreeMap<String, String>,
) {
    let session = session.into_iter().collect::<BTreeMap<_, _>>();
    for name in crate::instance::GRAPHICAL_SESSION_VARIABLES {
        if recipe.environment.contains_key(*name)
            || recipe.unset_environment.contains(*name)
            || process.unset_environment.contains(*name)
        {
            continue;
        }
        match selected
            .get(*name)
            .or_else(|| session.get(*name))
            .or_else(|| daemon.get(*name))
        {
            Some(value) => {
                process
                    .environment
                    .insert((*name).to_owned(), value.clone());
            }
            None => {
                process.environment.remove(*name);
            }
        }
    }
}

/// Materialize the exact constructor/process environment once, off HostLock.
/// Source execution replaces the recorded map; sourceless precedence remains
/// daemon, selected configuration, then recipe. Explicit and legacy account
/// removals are applied before any adapter/history/title constructor runs.
fn prepare_native_process_launch(
    launch: &chat::Launch,
    daemon: Option<BTreeMap<String, String>>,
    selected: &BTreeMap<String, String>,
    source: Option<&BTreeMap<String, String>>,
) -> Result<chat::Launch, ProtocolError> {
    let mut spec = chat::protocol::ProcessSpec::from(&launch.recipe);
    if let Some(daemon) = daemon {
        // A client older than this daemon, started inside another agent's
        // session, still sends that session along. Withhold it rather than
        // refuse the conversation.
        let selected = selected
            .iter()
            .filter(|(name, _)| !crate::agent::is_session_variable(name))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect::<BTreeMap<_, _>>();
        if selected.iter().any(|(name, value)| {
            !crate::model::agent_recovery::fresh_environment_key(
                launch.provider,
                name,
                value,
                false,
            )
        }) {
            return Err(error(
                "Native execution environment contains an unrelated or private variable",
            ));
        }
        spec.environment = sourceless_environment(daemon, selected, spec.environment);
    }
    if let Some(source) = source {
        spec.environment = source.clone();
    }
    let mut process_launch = launch.clone();
    process_launch.recipe.environment = spec.environment;
    process_launch.recipe.unset_environment = spec.unset_environment;
    // The effective home itself can select legacy managed-home removals.
    // Resolve those now too, so ProcessSpec::from cannot later scrub a
    // credential which a constructor already observed in the private launch.
    process_launch.recipe.unset_environment =
        crate::account::launch_credential_overrides(&process_launch.recipe);
    let removed = &process_launch.recipe.unset_environment;
    process_launch
        .recipe
        .environment
        .retain(|name, _| !removed.contains(name));
    Ok(process_launch)
}

#[cfg(target_os = "linux")]
fn daemon_shell_search_path(
    caller: Option<&BTreeMap<String, String>>,
    refresh: bool,
) -> Option<std::ffi::OsString> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    runtime.block_on(crate::account::probe::launch_shell_search_path(
        caller, refresh,
    ))
}

/// The cached login PATH is normally ready before startup admits a launch.
/// Recovery-only startup defers the shell until an independent launch asks.
#[cfg(target_os = "macos")]
pub(super) fn macos_login_search_path() -> Option<std::ffi::OsString> {
    use crate::account::probe;

    if !probe::shell_asked() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?
            .block_on(probe::search_path());
    }
    probe::shell_search_path()
}

/// Resolve the launch search path and return its baseline for upgrade checks.
#[cfg(target_os = "linux")]
fn resolve_provider_path(
    recipe: &mut crate::model::LaunchRecipe,
    recorded: Option<&str>,
    launcher: Option<&str>,
    shell: &std::ffi::OsStr,
) -> Option<Option<String>> {
    if recipe.unset_environment.contains("PATH") {
        return None;
    }
    let path = crate::account::probe::login_path::merge_provider_path(recorded, launcher, shell)?;
    if recipe.environment.get("PATH") == Some(&path) {
        return None;
    }
    Some(recipe.environment.insert("PATH".into(), path))
}

/// A fresh provider keeps its caller's tool order. Supply directories absent
/// from its PATH so a launcher can find dependencies installed for the user.
#[cfg(any(target_os = "macos", test))]
fn combined_login_search_path(
    recipe: &crate::model::LaunchRecipe,
    login_path: &std::ffi::OsStr,
) -> Option<String> {
    if recipe.unset_environment.contains("PATH") {
        return None;
    }
    let mut seen = std::collections::HashSet::new();
    let directories = recipe
        .environment
        .get("PATH")
        .into_iter()
        .flat_map(std::env::split_paths)
        .chain(std::env::split_paths(login_path).filter(|directory| directory.is_absolute()))
        .filter(|directory| seen.insert(directory.clone()));
    std::env::join_paths(directories).ok()?.into_string().ok()
}

/// Keep the headless agent's resolved search path before its exact launch
/// intent is persisted.
#[cfg(target_os = "linux")]
pub(super) fn record_agent_search_path(launch: &mut chat::Launch) {
    if launch.recipe.unset_environment.contains("PATH") {
        return;
    }
    let path = daemon_shell_search_path(None, true).and_then(|shell| {
        let launcher = launch.recipe.environment.get("PATH").map(String::as_str);
        crate::account::probe::login_path::merge_provider_path(None, launcher, &shell)
    });
    if let Some(path) = path
        && crate::model::agent_recovery::fresh_environment_key(launch.provider, "PATH", &path, true)
    {
        launch.recipe.environment.insert("PATH".into(), path);
    }
}

/// Keep the headless agent's resolved search path before its exact launch
/// intent is persisted. Restart can use that path without recording the
/// surrounding private account environment or probing another login shell.
#[cfg(target_os = "macos")]
pub(super) fn record_agent_login_path(launch: &mut chat::Launch) -> Result<(), ProtocolError> {
    let Some(login) = crate::account::probe::shell_search_path() else {
        return Ok(());
    };
    let materialized = prepare_native_process_launch(
        launch,
        Some(crate::model::agent_recovery::fresh_native_environment(
            launch.provider,
            false,
        )),
        &BTreeMap::new(),
        None,
    )?;
    if let Some(path) = combined_login_search_path(&materialized.recipe, &login)
        && crate::model::agent_recovery::fresh_environment_key(launch.provider, "PATH", &path, true)
    {
        launch.recipe.environment.insert("PATH".into(), path);
    }
    Ok(())
}

/// The environment `restore_upgrade` will start `launch` with in the next
/// daemon. A conversation whose terminal the successor restores before it
/// restarts from that terminal; any other, including one that merely names a
/// stopped terminal, starts as `start` starts every conversation without a
/// source. Selections the UI made for it are not saved, so they are not
/// restored.
fn upgrade_environment(
    launch: &chat::Launch,
    hosted_source: bool,
    daemon: BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, String> {
    let process_launch = prepare_native_process_launch(
        launch,
        (!hosted_source && !launch.needs_read_only_history()).then_some(daemon),
        &BTreeMap::new(),
        None,
    )
    .map_err(|error| error.message)?;
    let (mut spec, _) = chat::protocol::create_for_environment(&process_launch)?;
    spec.withhold_environment();
    Ok(spec.environment)
}

pub(super) fn validate_upgrade_environment(
    launch: &chat::Launch,
    hosted_source: bool,
    handle: &Handle,
) -> Result<(), String> {
    if handle.native_continuity().retains_provider() {
        // The authenticated holder retains the original execution environment;
        // a successor reconnects and never recreates it from daemon defaults.
        return Ok(());
    }
    let restored = upgrade_environment(
        launch,
        hosted_source,
        crate::model::agent_recovery::fresh_native_environment(launch.provider, false),
    )?;
    if !crate::account::same_execution_settings(&handle.recovery_environment(), &restored) {
        return Err(
            "Native execution environment cannot survive daemon upgrade without losing selected credentials or account settings. The updater can restore this conversation stopped after confirmation; no source was stopped."
                .into(),
        );
    }
    Ok(())
}

/// Preserve the exact paired descriptor already issued to the saved pane.
/// Resume hints are live observations; they do not replace that descriptor's
/// historical metadata. The exact process/thread is checked independently.
pub(super) fn restored_terminal_source(
    issued: &crate::model::TerminalSession,
    current: &crate::model::TerminalSession,
) -> Result<crate::model::TerminalSession, String> {
    let mut owner = current.clone();
    owner.continuity = issued.continuity.clone();
    owner.resume_hint = issued.resume_hint.clone();
    if owner != *issued
        || current
            .continuity
            .live_proof()
            .is_none_or(|proof| !proof.is_complete())
    {
        return Err("The exact paired terminal owner changed during upgrade".into());
    }
    let mut replacement = issued.clone();
    replacement.continuity = current.continuity.clone();
    Ok(replacement)
}

pub(super) fn restore_upgrade(
    host: &SharedHost,
    saved: &crate::upgrade::handoff::Chat,
) -> Result<(), String> {
    restore_upgrade_with_queue_budget(host, saved, &UpgradeRestoreQueueBudget::default())
}

pub(super) fn restore_upgrade_with_queue_budget(
    host: &SharedHost,
    saved: &crate::upgrade::handoff::Chat,
    queue_budget: &UpgradeRestoreQueueBudget,
) -> Result<(), String> {
    if saved.source.native_continuity.retains_provider() {
        native_recovery::restore(host, 0, &saved.source)?;
        return Ok(());
    }
    if saved.launch.needs_read_only_history() {
        return Err("The saved Claude working directory is unavailable, so only its conversation history can be opened".into());
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut session = crate::upgrade::handoff::restored_chat(&saved.source, &saved.launch)?;
    // Every provider keeps the descriptor already issued to windows. The
    // checkpoint's normalized resume arguments are execution context only.
    let upgrade_restart = Some(UpgradeRestart {
        launch: &saved.launch,
        queue_budget,
    });
    let source = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        session.proof = Some(state.proof().clone());
        if let Some(terminal) = session.terminal.as_mut() {
            if state.terminals.contains_key(&terminal.id) {
                let current = state
                    .descriptor(0, terminal.id)
                    .map_err(|error| error.message)?
                    .session;
                **terminal = restored_terminal_source(terminal, &current)?;
            } else {
                terminal.continuity = crate::model::TerminalContinuity::RelaunchAvailable {
                    recipe: session
                        .launch
                        .terminal_recipe()
                        .ok_or("Native exact recipe unavailable")?,
                    last_exit: None,
                };
            }
        }
        state
            .terminals
            .contains_key(&session.id)
            .then(|| state.proof().clone())
    };
    // A durable native-chat checkpoint already records the user's selection.
    // Re-verify its loaded thread and new source process rather than requiring
    // another UI confirmation or treating its cwd as identity.
    let selection = if session.launch.provider == Provider::Codex && source.is_some() {
        let handle = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .terminals
            .get(&session.id)
            .ok_or("Restored Codex source disappeared")?
            .handle
            .clone();
        Some(restore_selection(&handle, &session.launch, deadline)?)
    } else {
        None
    };
    let response = start_with_execution(
        host,
        0,
        session,
        source,
        false,
        selection,
        Default::default(),
        None,
        upgrade_restart,
        None,
    )
    .map_err(|error| error.message)?;
    let id = match response {
        ServerResponse::ChatAttached { session, .. } => session.id,
        _ => return Err("Native restore did not attach its exact session".into()),
    };
    let handle = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = state.chats.get(&id) else {
            return Err("Restored native chat disappeared before its confirmation".into());
        };
        record.handle.clone()
    };
    // Startup, loaded-thread verification, and native confirmation share one deadline.
    loop {
        // This polls at 50 Hz: only accessors that neither rebuild the transcript
        // window nor clone a snapshot belong here, because the actor needs the
        // very store and state locks to persist what this loop is waiting for.
        if crate::daemon::termination_requested() {
            return Err("daemon termination was requested during upgrade restore".into());
        }
        if let Some(failure) = handle.failure() {
            return Err(failure);
        }
        if handle.is_completed() {
            return Err(
                "Restored native provider exited before confirming its exact conversation".into(),
            );
        }
        let queued = handle.startup_lock_wait();
        if let Some(actual) = handle.confirmed_session_id() {
            if Some(&actual) != saved.launch.session_id.as_ref() {
                return Err("The restarted provider confirmed a different conversation".into());
            }
            break;
        }
        // Time its server spent queued behind another Codex's startup lock is
        // not this conversation's own startup; its listener wait bounds that.
        if Instant::now() >= deadline + queued {
            return Err("The restarted provider did not confirm its conversation in time".into());
        }
        thread::sleep(Duration::from_millis(20));
    }
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    let Some(record) = state.chats.get_mut(&saved.source.id) else {
        return Err("Restored native chat disappeared before its confirmation".into());
    };
    record.subscribers.remove(&0);
    record.observations.remove(&0);
    let mut recovered = saved.clone();
    recovered.restrict_recovery_lineage_to_confirmed_thread();
    let mut sources = recovered.previous_sources;
    sources.push(crate::upgrade::handoff::ChatSource {
        source: recovered.source,
        launch: recovered.launch,
    });
    state.upgrade_chats.insert(saved.source.id, sources);
    Ok(())
}

/// Positively stops whatever [`restore_upgrade`] started for one relaunched
/// conversation whose restart failed, so that conversation alone is left to
/// reopen while the rest of the update's restore continues.
///
/// Ok means nothing of this restart runs: its actor joined after releasing its
/// holder, which reaps the provider and everything it started, and its record
/// and socket allocation are gone. An error means that teardown is unproven,
/// so nothing may replace the conversation and the caller keeps the whole
/// checkpoint for explicit recovery.
pub(super) fn stop_failed_upgrade_restore(
    host: &SharedHost,
    saved: &crate::upgrade::handoff::Chat,
    preserve_notices: bool,
) -> Result<(), String> {
    let id = saved.source.id;
    let (target, terminal, session) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&id);
        let session = record
            .map(|record| record.session.clone())
            .unwrap_or_else(|| saved.source.clone());
        let paired = session.terminal.as_deref().filter(|source| source.id == id);
        let terminal = match (paired, state.terminals.get(&id)) {
            (Some(source), Some(terminal)) => {
                let source = if let Some(record) = record {
                    if !matches_paired_terminal(&terminal.session, source, state.proof())
                        || !record
                            .paired_terminal
                            .as_ref()
                            .is_some_and(|expected| terminal.handle.same_worker(expected))
                    {
                        return Err("The failed restart's paired terminal changed; its replacement was not stopped".into());
                    }
                    source.clone()
                } else {
                    // A failure before publishing the chat can still leave
                    // its checkpointed TUI running. Match its issued source
                    // and current daemon proof before capturing that worker.
                    let current = state.descriptor(0, id).map_err(|error| error.message)?;
                    restored_terminal_source(source, &current.session)?
                };
                Some((source, terminal.handle.clone()))
            }
            (None, Some(_)) => {
                return Err("The failed restart's paired terminal cannot be identified".into());
            }
            (_, None) => None,
        };
        (record.map(CloseTarget::from_record), terminal, session)
    };
    if let Some(target) = &target {
        let handle = &target.handle;
        handle.close()?;
        if !handle.is_completed() {
            return Err("The failed restart's provider teardown did not complete".into());
        }
        super::agent_execution::flush_observations(host, id, target.instance)?;
        if handle.actor_identity().is_some() {
            // The previous agent binding still belongs to the checkpoint.
            retained_actor::finish_failed_upgrade_restart(host, handle, &session)?;
            super::agent_execution::registry(host)?
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .retire_agent_process_authority(
                    &crate::agent_execution::HostedSession::Chat(session.clone()),
                    true,
                )?;
        }
    }
    let require_current = |state: &HostState| -> Result<(), String> {
        // A start that failed before publishing its record has nothing here,
        // but a start or handoff still in flight would.
        if state.chat_spawning.contains_key(&id)
            || state.native_actor_startups.contains_key(&id)
            || state.native_closing.contains_key(&id)
            || state.chat_handoffs.contains_key(&id)
        {
            return Err("The failed restart's startup has not settled".into());
        }
        match (&target, state.chats.get(&id)) {
            (Some(target), Some(record)) if target.matches(record) => {}
            (None, None) => {}
            _ => return Err("The failed restart's actor changed while it was stopped".into()),
        }
        if let Some((source, handle)) = &terminal
            && state.terminals.get(&id).is_none_or(|record| {
                !matches_paired_terminal(&record.session, source, state.proof())
                    || !record.handle.same_worker(handle)
            })
        {
            return Err("The failed restart's paired terminal changed while it was stopped".into());
        }
        Ok(())
    };
    {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        require_current(&state)?;
    }
    if let Some((_, terminal)) = &terminal {
        terminal.shutdown().map_err(|error| error.to_string())?;
    }
    // Only a holder that outlived its release could still claim this id.
    if has_native_owner(&saved.source).map_err(|error| error.message)? {
        return Err("The failed restart left its native holder registered".into());
    }
    return_listener_allocation_checked(&session, true)?;
    let record = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        require_current(&state)?;
        let record = state.remove_chat(id);
        if record.is_some() {
            state.inventory_changed();
            if !preserve_notices && let Some(notifications) = &state.notifications {
                notifications.retire(id);
            }
        }
        if terminal.is_some() {
            state.retire_terminal(id);
        }
        record
    };
    drop(record);
    Ok(())
}

pub(super) fn owns_codex_listener(session: &Session) -> bool {
    session.owns_codex_listener()
}

/// Check a paired managed presentation before the terminal worker itself can
/// stop. This is read-only; the actor path repeats its checks after teardown.
pub(super) fn preflight_for_terminal_close(
    host: &SharedHost,
    terminal_id: TerminalId,
    expected: &crate::terminal::TerminalHandle,
) -> Result<(), ProtocolError> {
    let source = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .chats
            .get(&terminal_id)
            .filter(|record| {
                (record.session.launch.provider == Provider::Codex
                    || record.owns_execution_console())
                    && record
                        .session
                        .terminal
                        .as_ref()
                        .is_some_and(|source| source.id == terminal_id)
            })
            .map(|record| {
                if !record
                    .paired_terminal
                    .as_ref()
                    .is_some_and(|handle| handle.same_worker(expected))
                    || !state
                        .terminals
                        .get(&terminal_id)
                        .is_some_and(|current| current.handle.same_worker(expected))
                {
                    return Err(unavailable(
                        "The terminal worker no longer belongs to this provider pairing",
                    ));
                }
                Ok(record.session.clone())
            })
            .transpose()?
    };
    if let Some(source) = source {
        super::agent_execution::preflight_retirement(host, &source).map_err(unavailable)?;
    }
    Ok(())
}

/// Close only the actor inspected before leaving the host lock. A replacement
/// with the same durable ID must not be stopped or retired by an old receipt.
pub(super) fn close_terminal_actor(
    host: &SharedHost,
    terminal_id: TerminalId,
    handle: &Handle,
) -> Result<(), ProtocolError> {
    let (owners, closing) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = state
            .chats
            .get(&terminal_id)
            .filter(|record| record.handle.same_attachment(handle))
        else {
            // An old close receipt has no authority over a new attachment.
            return Ok(());
        };
        let owners = paired_close::Owners::capture(&state, record)?;
        let closing = capacity::Reservation::closing(host, &mut state, &owners.target.source)?;
        (owners, closing)
    };
    super::agent_execution::preflight_retirement(host, &owners.target.source)
        .map_err(unavailable)?;
    owners.close(host, &closing, None)?;
    owners.require_current(host, &closing)?;
    // A holder that died before its Release left the allocation behind.
    let _ = return_listener_allocation(&owners.target.source);
    // Preserve the exact closed owners until durable execution retirement succeeds.
    super::agent_execution::retired(host, &owners.target.source).map_err(unavailable)?;
    let removed = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        owners.require_locked(&state, &closing)?;
        // Explicit terminal close retains its completed descriptor for history
        // and the caller's exact-worker attention fence. A successful native
        // handoff removes the old pair when it publishes its replacement.
        let record = state
            .remove_chat(terminal_id)
            .expect("validated exact attachment");
        state.inventory_changed();
        record
    };
    drop(removed);
    super::state::retire_recovered_upgrade_chat(host, terminal_id);
    Ok(())
}

#[cfg(test)]
pub(in crate::host) mod tests;

/// Whether inventory lists `record`'s chat, apart from any reservation that
/// fences it.
pub(super) fn lists_chat_record(state: &HostState, record: &Record) -> bool {
    record.handle.owns_work()
        || record.returning_terminal
        || state
            .native_actor_startups
            .get(&record.session.id)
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
            .values()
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
