//! Leaf-locked per-chat presentation, subscription, and observation state.
//!
//! Streaming chat updates (`Update::Presentation`, `Update::Activity`,
//! `Update::AccountUsage`, `Update::AgentAddresses`, `Update::ActiveModel`,
//! `Update::Schedule`, `Update::BackgroundCommands`, `Update::Latest`,
//! `Update::SideAnswer`, `Update::RecordChanged`, `Update::TurnStarted`, `Update::PromptAvailable`, `Update::FailureChanged`, `Update::QueueEnded`,
//! `Update::LeftToDo`, `Update::ForkMade`,
//! `Update::ConversationNameChanged`, `Update::Attention`,
//! `Update::AttentionContext`) and interactive chat RPCs (`ChatRead`,
//! `ChatCommand`, `ChatDeliver`, `ChatVisibility`, `ChatAcknowledge`,
//! `ChatHoldsFollowups`) read and mutate this state without serializing on
//! `HostMutex<HostState>`.
//!
//! # Lock order
//!
//! `HostMutex<HostState>` -> `SharedChatPresentation` (outer map, held only to
//! clone an `Arc<Mutex<ChatStream>>`) -> `ChatStream` -> `SharedWatchers` ->
//! `SharedHeldFollowups`. Never acquire `HostMutex<HostState>` while holding
//! any of these locks.

use super::{Observation, Record, unavailable};
use crate::{
    agent::Provider,
    chat::runtime::Handle,
    host::{
        delivery::publish,
        lock::{LeafGuard, LeafMutex, LeafWatchSet, rank},
        state::{ClientId, watchers::SharedWatchers},
    },
    model::{HostSessionProof, TerminalId},
    terminal_ipc::{ProtocolError, ProtocolErrorCode, ServerMessage},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Deref,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// What this daemon knows of the permission mode a chat's process started in.
/// That can be another than the launch names, as an administrator's settings can
/// have it. Unlike one the process goes to later, it isn't kept for the next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host) enum StartMode {
    /// An earlier daemon opened the process, and can have kept nothing of a
    /// mode it was given since.
    Unknown,
    /// This daemon opened it, and hasn't seen one yet.
    Unseen,
    /// It still had this one when it was looked at last.
    Has(String),
    /// It was given another, or went to one by itself.
    Left,
}

pub(in crate::host) struct ChatStream {
    pub(in crate::host) handle: Handle,
    pub(in crate::host) execution_instance: uuid::Uuid,
    pub(in crate::host) session: crate::chat::Session,
    pub(in crate::host) subscribers: BTreeMap<ClientId, bool>,
    pub(in crate::host) observations: BTreeMap<ClientId, Observation>,
    // A failed terminal spawn must keep the closed actor's execution context
    // retryable and must not disappear through recovery or daemon upgrade.
    pub(in crate::host) returning_terminal: bool,
    /// The terminal such a chat still waits for: one that started, but
    /// couldn't be shown in the chat's place.
    pub(in crate::host) returning_to: Option<crate::model::TerminalId>,
    /// Its helper retired for a resume, but the phone still needs its last
    /// presentation until a successor has actually taken over.
    pub(super) retired_for_resume: bool,
    /// Whether this attachment has already queued a `provider_ended` update
    /// for its confirmed provider exit or retirement.
    pub(in crate::host) provider_end_noted: bool,
    /// The permission mode its process started in.
    pub(in crate::host) start_mode: StartMode,
    /// Whether its process began the conversation, in a permission mode that
    /// is still to be noted.
    pub(in crate::host) starts_unnoted: bool,
    /// Whether `changed_for_instance` has already handled a live attention or
    /// settling activity callback for this stream, so post-adoption
    /// reconciliation does not duplicate or overwrite it.
    pub(in crate::host) attention_observed: bool,
    /// Resident generation at which post-adoption reconciliation recorded a
    /// `Waiting` notice, so an in-flight live `Waiting` callback for the same
    /// or an older generation does not duplicate or overwrite it.
    pub(in crate::host) reconciled_waiting_generation: Option<u64>,
}

impl ChatStream {
    pub(in crate::host) fn shared(
        handle: Handle,
        execution_instance: uuid::Uuid,
        session: &crate::chat::Session,
        subscribers: BTreeMap<ClientId, bool>,
        observations: BTreeMap<ClientId, Observation>,
    ) -> Arc<LeafMutex<Self>> {
        Arc::new(LeafMutex::new(
            "chat_stream",
            rank::CHAT_STREAM,
            Self {
                handle,
                execution_instance,
                session: session.clone(),
                subscribers,
                observations,
                returning_terminal: false,
                returning_to: None,
                retired_for_resume: false,
                provider_end_noted: false,
                start_mode: StartMode::Unknown,
                starts_unnoted: false,
                attention_observed: false,
                reconciled_waiting_generation: None,
            },
        ))
    }

    pub(super) fn current_session(&self) -> crate::chat::Session {
        let mut session = self.session.clone();
        session.launch.session_id = self.handle.session_id();
        session.native_continuity = self.handle.native_continuity();
        session
    }

    pub(super) fn completed_queue_owner(
        &self,
        source: &crate::chat::Session,
        execution: Option<uuid::Uuid>,
    ) -> bool {
        self.handle.is_completed() && self.ended_queue_owner(source, execution)
    }

    /// [`Self::completed_queue_owner`], from when the ended queue can be read
    /// and saved, which is a little before the handle completes.
    pub(super) fn ended_queue_owner(
        &self,
        source: &crate::chat::Session,
        execution: Option<uuid::Uuid>,
    ) -> bool {
        execution.is_none_or(|instance| instance == self.execution_instance)
            && (&self.session == source || &self.current_session() == source)
            && !self.handle.is_read_only_history()
            && !self.returning_terminal
            && !self.handle.is_close_only()
    }

    pub(super) fn is_live_chat(&self) -> bool {
        !self.returning_terminal
            && !self.handle.is_completed()
            && !self.handle.is_read_only_history()
    }

    pub(super) fn require_attached(&self, client: ClientId) -> Result<(), ProtocolError> {
        if self.handle.is_close_only() {
            return Err(unavailable(
                "This exact retained actor is reserved for cleanup",
            ));
        }
        if !self.subscribers.contains_key(&client) {
            return Err(ProtocolError::new(
                ProtocolErrorCode::PermissionDenied,
                "Client is not attached to this chat",
                false,
            ));
        }
        Ok(())
    }

    pub(super) fn is_visible_to(&self, client: ClientId) -> bool {
        self.subscribers.get(&client).copied().unwrap_or(false)
    }

    pub(super) fn any_visible(&self) -> bool {
        self.subscribers.values().any(|visible| *visible)
    }

    pub(super) fn unsubscribed_history(&self) -> bool {
        self.handle.is_read_only_history() && self.subscribers.is_empty()
    }

    pub(super) fn subscribe(&mut self, client: ClientId) -> bool {
        if let std::collections::btree_map::Entry::Vacant(entry) = self.subscribers.entry(client) {
            entry.insert(false);
            self.observations.insert(
                client,
                Observation {
                    after_generation: self.handle.observe_next_update(),
                    ..Observation::default()
                },
            );
            true
        } else {
            false
        }
    }

    /// Only the last visible subscriber leaving changes the actor's visibility.
    pub(super) fn detach(&mut self, client: ClientId) -> bool {
        self.observations.remove(&client);
        let removed = self.subscribers.remove(&client);
        if removed == Some(true) && !self.any_visible() {
            self.handle.set_visible(false);
        }
        removed.is_some() && self.unsubscribed_history()
    }

    pub(super) fn set_visibility(
        &mut self,
        client: ClientId,
        visible: bool,
    ) -> Result<(), ProtocolError> {
        self.require_attached(client)?;
        let previous = self.subscribers.insert(client, visible);
        if previous != Some(visible) && !visible {
            self.handle.observe_next_update();
        }
        self.handle.set_visible(self.any_visible());
        Ok(())
    }

    pub(super) fn acknowledge(
        &mut self,
        client: ClientId,
        epoch: u64,
    ) -> Result<bool, ProtocolError> {
        self.require_attached(client)?;
        let observation = self.observations.entry(client).or_default();
        if epoch <= observation.epoch {
            return Ok(false);
        }
        observation.acknowledge(epoch, self.handle.observe_next_update());
        Ok(true)
    }
}

/// Leaf-locked registry of live [`ChatStream`] handles shared between
/// [`super::super::state::HostLock`] and [`super::super::state::HostState`].
#[derive(Clone)]
pub(in crate::host) struct SharedChatPresentation {
    proof: Arc<HostSessionProof>,
    watchers: SharedWatchers,
    leaf_watch: Arc<LeafWatchSet>,
    streams: Arc<LeafMutex<BTreeMap<TerminalId, Arc<LeafMutex<ChatStream>>>>>,
    retiring_providers: Arc<LeafMutex<BTreeSet<TerminalId>>>,
    has_unconfirmed_deliberate_closes: Arc<AtomicBool>,
    #[cfg(target_os = "linux")]
    has_deferred_native: Arc<AtomicBool>,
}

pub(super) struct DetachOutcome {
    pub(super) recheck_history_readers: bool,
    pub(super) has_subscribers: bool,
}

pub(super) enum CompletedQueueLookup {
    Resident(uuid::Uuid, Handle),
    SameExecutionNotOwner,
    None,
}

impl SharedChatPresentation {
    pub(in crate::host) fn new(
        proof: Arc<HostSessionProof>,
        watchers: SharedWatchers,
        leaf_watch: Arc<LeafWatchSet>,
    ) -> Self {
        Self {
            proof,
            watchers,
            streams: Arc::new(LeafMutex::watched(
                "chat_presentation",
                rank::PRESENTATION,
                Arc::clone(&leaf_watch),
                BTreeMap::new(),
            )),
            retiring_providers: Arc::new(LeafMutex::watched(
                "retiring_providers",
                rank::LEAF,
                Arc::clone(&leaf_watch),
                BTreeSet::new(),
            )),
            leaf_watch,
            has_unconfirmed_deliberate_closes: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "linux")]
            has_deferred_native: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn mark_retiring(&self, id: TerminalId) {
        self.retiring_providers.lock().insert(id);
    }

    pub(super) fn clear_retiring(&self, id: TerminalId) {
        self.retiring_providers.lock().remove(&id);
    }

    pub(in crate::host) fn is_retiring(&self, id: TerminalId) -> bool {
        self.retiring_providers.lock().contains(&id)
    }

    #[cfg(target_os = "linux")]
    pub(in crate::host) fn has_deferred_native(&self) -> bool {
        self.has_deferred_native.load(Ordering::Acquire)
    }

    #[cfg(target_os = "linux")]
    pub(in crate::host) fn set_has_deferred_native(&self, value: bool) {
        self.has_deferred_native.store(value, Ordering::Release);
    }

    pub(in crate::host) fn has_unconfirmed_deliberate_closes(&self) -> bool {
        self.has_unconfirmed_deliberate_closes
            .load(Ordering::Acquire)
    }

    pub(in crate::host) fn set_has_unconfirmed_deliberate_closes(&self, value: bool) {
        self.has_unconfirmed_deliberate_closes
            .store(value, Ordering::Release);
    }

    pub(super) fn register(&self, id: TerminalId, stream: Arc<LeafMutex<ChatStream>>) {
        stream.attach_watch(Arc::clone(&self.leaf_watch));
        self.streams.lock().insert(id, stream);
    }

    pub(super) fn unregister(&self, id: TerminalId) {
        self.streams.lock().remove(&id);
    }

    #[cfg(test)]
    pub(super) fn clear(&self) {
        self.streams.lock().clear();
    }

    /// Clones the per-chat stream handle and immediately releases the outer
    /// map mutex so concurrent conversations never contend with each other.
    pub(in crate::host) fn stream(&self, id: TerminalId) -> Option<Arc<LeafMutex<ChatStream>>> {
        self.streams.lock().get(&id).cloned()
    }

    pub(in crate::host) fn contains(&self, id: TerminalId) -> bool {
        self.streams.lock().contains_key(&id)
    }

    /// Captures the authoritative session and actor handle for a matching native
    /// execution instance without acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn observation_target(
        &self,
        id: TerminalId,
        instance: uuid::Uuid,
    ) -> Option<(crate::chat::Session, Handle)> {
        let stream = self.stream(id)?;
        let guard = stream.lock();
        (guard.execution_instance == instance)
            .then(|| (guard.session.clone(), guard.handle.clone()))
    }

    /// Captures a hosted chat's launch and confirmed provider conversation ID
    /// for transcript lookups without acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn transcript_source(
        &self,
        id: TerminalId,
    ) -> Option<(crate::chat::Launch, Option<String>)> {
        let stream = self.stream(id)?;
        let guard = stream.lock();
        Some((
            guard.session.launch.clone(),
            guard.handle.confirmed_session_id(),
        ))
    }

    /// Captures all hosted chat IDs without acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn chat_ids(&self) -> std::collections::HashSet<TerminalId> {
        self.streams.lock().keys().copied().collect()
    }

    /// Whether `source` matches a non-completed chat hosted by this daemon,
    /// checked without acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn has_live_chat_source(&self, source: &crate::chat::Session) -> bool {
        let Some(stream) = self.stream(source.id) else {
            return false;
        };
        let guard = stream.lock();
        !guard.handle.is_completed()
            && crate::agent_execution::same_chat_process(&guard.session, source)
    }

    /// Returns the actor handle for `source` when it matches the hosted chat's
    /// process identity, without acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn chat_handle_for_source(
        &self,
        source: &crate::chat::Session,
    ) -> Option<Handle> {
        let stream = self.stream(source.id)?;
        let guard = stream.lock();
        crate::agent_execution::same_chat_process(&guard.session, source)
            .then(|| guard.handle.clone())
    }

    /// Returns the actor handle for `source` when its provider is running and
    /// matches the hosted chat's process identity, without acquiring
    /// `HostMutex<HostState>`.
    pub(in crate::host) fn live_chat_handle(
        &self,
        source: &crate::chat::Session,
    ) -> Option<Handle> {
        let stream = self.stream(source.id)?;
        let guard = stream.lock();
        (guard.handle.provider_running()
            && crate::agent_execution::same_chat_process(&guard.session, source))
        .then(|| guard.handle.clone())
    }

    /// Returns the hosted session and actor handle for `source` when its
    /// provider is running and matches `source`'s process identity, without
    /// acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn running_chat_for_process(
        &self,
        source: &crate::chat::Session,
    ) -> Option<(crate::chat::Session, Handle)> {
        let stream = self.stream(source.id)?;
        let guard = stream.lock();
        (guard.handle.provider_running()
            && crate::agent_execution::same_chat_process(&guard.session, source))
        .then(|| (guard.session.clone(), guard.handle.clone()))
    }

    /// Returns the hosted execution instance when `source` matches a completed
    /// chat's process identity, without acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn completed_execution_instance_for_process(
        &self,
        source: &crate::chat::Session,
    ) -> Option<uuid::Uuid> {
        let stream = self.stream(source.id)?;
        let guard = stream.lock();
        (guard.handle.is_completed()
            && crate::agent_execution::same_chat_process(&guard.session, source))
        .then_some(guard.execution_instance)
    }

    /// Returns the hosted session and actor handle when `id` is not completed,
    /// without acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn non_completed_chat(
        &self,
        id: TerminalId,
    ) -> Option<(crate::chat::Session, Handle)> {
        let stream = self.stream(id)?;
        let guard = stream.lock();
        (!guard.handle.is_completed()).then(|| (guard.session.clone(), guard.handle.clone()))
    }

    /// Returns the actor handle when `source` matches a non-completed hosted
    /// chat's process identity, without acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn non_completed_handle_for_process(
        &self,
        source: &crate::chat::Session,
    ) -> Option<Handle> {
        let stream = self.stream(source.id)?;
        let guard = stream.lock();
        (!guard.handle.is_completed()
            && crate::agent_execution::same_chat_process(&guard.session, source))
        .then(|| guard.handle.clone())
    }

    /// Returns the hosted session descriptor for `id` without acquiring
    /// `HostMutex<HostState>`.
    pub(in crate::host) fn session(&self, id: TerminalId) -> Option<crate::chat::Session> {
        let stream = self.stream(id)?;
        Some(stream.lock().session.clone())
    }

    /// Returns the queue-recipient account scope fingerprint for `session`
    /// when it matches a ready, non-completed retained JSON-lines chat,
    /// without acquiring `HostMutex<HostState>`.
    pub(super) fn queue_recipient_scope(&self, session: &crate::chat::Session) -> Option<[u8; 32]> {
        if !crate::chat::runtime::supports_retained_json_lines(session.launch.provider)
            || session.launch.session_id.is_none()
        {
            return None;
        }
        let stream = self.stream(session.id)?;
        let guard = stream.lock();
        if guard.current_session() != *session
            || guard.returning_terminal
            || !guard.handle.is_ready()
            || guard.handle.is_completed()
            || guard.handle.confirmed_session_id() != session.launch.session_id
        {
            return None;
        }
        guard
            .handle
            .launch_account_scope()
            .ok()
            .map(crate::account::scope::LaunchAccountScope::queue_fingerprint)
    }

    /// Returns the ended queue owner's execution instance and handle for
    /// `source` without acquiring `HostMutex<HostState>`.
    pub(super) fn ended_queue_owner(
        &self,
        source: &crate::chat::Session,
        execution: Option<uuid::Uuid>,
    ) -> Option<(uuid::Uuid, Handle)> {
        let stream = self.stream(source.id)?;
        let guard = stream.lock();
        guard
            .ended_queue_owner(source, execution)
            .then(|| (guard.execution_instance, guard.handle.clone()))
    }

    /// Looks up a hosted completed-queue owner for `source`, distinguishing
    /// when `execution` matches a resident chat that is not a completed queue
    /// owner, without acquiring `HostMutex<HostState>`.
    pub(super) fn completed_queue_lookup(
        &self,
        source: &crate::chat::Session,
        execution: Option<uuid::Uuid>,
    ) -> CompletedQueueLookup {
        let Some(stream) = self.stream(source.id) else {
            return CompletedQueueLookup::None;
        };
        let guard = stream.lock();
        if guard.completed_queue_owner(source, execution) {
            return CompletedQueueLookup::Resident(guard.execution_instance, guard.handle.clone());
        }
        if execution.is_some_and(|execution| guard.execution_instance == execution) {
            return CompletedQueueLookup::SameExecutionNotOwner;
        }
        CompletedQueueLookup::None
    }

    /// Re-verifies completed-queue ownership for `source` after reading its
    /// bytes outside `HostState`, without acquiring `HostMutex<HostState>`.
    pub(super) fn verify_completed_queue_source(
        &self,
        source: &crate::chat::Session,
        execution: Option<uuid::Uuid>,
        used_resident: Option<(uuid::Uuid, &Handle)>,
        mismatch: bool,
        archive_returned: impl FnOnce(uuid::Uuid) -> bool,
    ) -> bool {
        match used_resident {
            Some((instance, handle)) => self.stream(source.id).is_some_and(|stream| {
                let guard = stream.lock();
                guard.completed_queue_owner(source, execution)
                    && guard.execution_instance == instance
                    && guard.handle.same_attachment(handle)
                    && !archive_returned(instance)
            }),
            None => {
                mismatch
                    || execution.is_none_or(|execution| {
                        self.stream(source.id)
                            .is_none_or(|stream| stream.lock().execution_instance != execution)
                    })
            }
        }
    }

    /// Checks whether a newly attached subscriber should receive exited-queue
    /// announcements for `attached`, returning `(check_prior_execution,
    /// announce_current)` without acquiring `HostMutex<HostState>`.
    pub(super) fn exited_queue_attach_check(
        &self,
        client: ClientId,
        requested: &crate::chat::Session,
        attached: &crate::chat::Session,
        resident: uuid::Uuid,
    ) -> Option<(bool, bool)> {
        let stream = self.stream(attached.id)?;
        let guard = stream.lock();
        if guard.execution_instance != resident
            || guard.returning_terminal
            || guard.handle.is_read_only_history()
            || !guard.subscribers.contains_key(&client)
        {
            return None;
        }
        let check_prior = true;
        let announce_current = guard.completed_queue_owner(requested, Some(resident))
            && guard.completed_queue_owner(attached, Some(resident));
        Some((check_prior, announce_current))
    }

    /// Captures current sessions for live, non-returning, non-history chats in
    /// `candidates` (excluding `exclude`) without acquiring
    /// `HostMutex<HostState>`.
    pub(in crate::host) fn live_chat_sessions(
        &self,
        candidates: impl IntoIterator<Item = TerminalId>,
        exclude: TerminalId,
    ) -> Vec<crate::chat::Session> {
        candidates
            .into_iter()
            .filter(|&id| id != exclude)
            .filter_map(|id| {
                let stream = self.stream(id)?;
                let guard = stream.lock();
                guard.is_live_chat().then(|| guard.current_session())
            })
            .collect()
    }

    /// Whether `id` is hosted as a close-only cleanup attachment, checked
    /// without acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn is_close_only(&self, id: TerminalId) -> bool {
        self.stream(id)
            .is_some_and(|stream| stream.lock().handle.is_close_only())
    }

    /// Verifies that the hosted chat for `session.id` still matches `session`,
    /// `handle`, and `execution_instance` after loading a snapshot, without
    /// acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn verify_snapshot_attachment(
        &self,
        session: &crate::chat::Session,
        handle: &Handle,
        execution_instance: uuid::Uuid,
    ) -> Result<(), ProtocolError> {
        let Some(stream) = self.stream(session.id) else {
            return Err(super::retryable_unavailable(
                "Native attachment changed while its exact snapshot was loading",
            ));
        };
        let guard = stream.lock();
        if guard.session == *session
            && guard.execution_instance == execution_instance
            && guard.handle.same_attachment(handle)
        {
            return Ok(());
        }
        let changed_identity = guard.session.launch.provider != session.launch.provider
            || guard.session.launch.recipe != session.launch.recipe
            || guard.session.launch.session_id != session.launch.session_id;
        Err(if changed_identity {
            super::unavailable("Native attachment changed while its exact snapshot was loading")
        } else {
            super::retryable_unavailable(
                "Native attachment changed while its exact snapshot was loading",
            )
        })
    }

    /// Whether another native chat owned by this daemon (other than `terminal`
    /// and not paired with a terminal) hosts the live provider process
    /// `provider`, checked without acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn hosts_other_live_native_provider(
        &self,
        terminal: TerminalId,
        provider: &crate::daemon::holder_registry::Process,
    ) -> bool {
        let streams: Vec<_> = self
            .streams
            .lock()
            .iter()
            .filter(|&(&id, _)| id != terminal)
            .map(|(_, stream)| stream.clone())
            .collect();
        streams.into_iter().any(|stream| {
            let guard = stream.lock();
            guard.session.terminal.is_none()
                && guard.session.proof.as_ref() == Some(self.proof.as_ref())
                && guard.handle.hosts_live_native_provider(provider)
        })
    }

    /// Captures each hosted chat's current provider conversation ID (confirmed
    /// or initial launch) for transcript resolution without acquiring
    /// `HostMutex<HostState>`.
    pub(in crate::host) fn conversation_ids(
        &self,
        exclude: &std::collections::HashSet<TerminalId>,
    ) -> Vec<(TerminalId, String)> {
        let streams: Vec<_> = self
            .streams
            .lock()
            .iter()
            .filter(|(id, _)| !exclude.contains(id))
            .map(|(&id, stream)| (id, stream.clone()))
            .collect();
        streams
            .into_iter()
            .filter_map(|(id, stream)| {
                let guard = stream.lock();
                let conversation = guard
                    .handle
                    .confirmed_session_id()
                    .or_else(|| guard.session.launch.session_id.clone())?;
                Some((id, conversation))
            })
            .collect()
    }

    /// Captures all hosted chat workers for directory projection without
    /// acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn hosted_entries(
        &self,
    ) -> Vec<(TerminalId, Provider, PathBuf, Handle, bool)> {
        let streams: Vec<_> = self
            .streams
            .lock()
            .iter()
            .map(|(&id, stream)| (id, stream.clone()))
            .collect();
        let retiring: BTreeSet<TerminalId> = self.retiring_providers.lock().clone();
        streams
            .into_iter()
            .map(|(id, stream)| {
                let guard = stream.lock();
                (
                    id,
                    guard.session.launch.provider,
                    guard.session.launch.recipe.working_directory.clone(),
                    guard.handle.clone(),
                    retiring.contains(&id),
                )
            })
            .collect()
    }

    /// Whether the agent of chat `id` ended and a message can start it again.
    pub(in crate::host) fn resumes_ended(&self, id: TerminalId) -> bool {
        let Some(stream) = self.streams.lock().get(&id).cloned() else {
            return false;
        };
        let (handle, returning) = {
            let stream = stream.lock();
            (stream.handle.clone(), stream.returning_terminal)
        };
        !returning && super::resumes_ended(&handle)
    }

    /// Captures one hosted chat worker for point directory lookup without
    /// acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn hosted_entry(
        &self,
        id: TerminalId,
    ) -> Option<(Provider, PathBuf, Handle, bool)> {
        let stream = self.stream(id)?;
        let retiring = self.is_retiring(id);
        let guard = stream.lock();
        Some((
            guard.session.launch.provider,
            guard.session.launch.recipe.working_directory.clone(),
            guard.handle.clone(),
            retiring,
        ))
    }

    /// Captures each live chat's subscribed client IDs without acquiring
    /// `HostMutex<HostState>`.
    pub(in crate::host) fn subscriber_snapshot(&self) -> Vec<(TerminalId, Vec<ClientId>)> {
        let streams: Vec<_> = self
            .streams
            .lock()
            .iter()
            .map(|(&id, stream)| (id, stream.clone()))
            .collect();
        streams
            .into_iter()
            .map(|(id, stream)| {
                let guard = stream.lock();
                (id, guard.subscribers.keys().copied().collect())
            })
            .collect()
    }

    fn snapshot_streams(&self) -> Vec<(TerminalId, Arc<LeafMutex<ChatStream>>)> {
        self.streams
            .lock()
            .iter()
            .map(|(id, stream)| (*id, Arc::clone(stream)))
            .collect()
    }

    pub(in crate::host) fn is_unsubscribed_history(&self, id: TerminalId) -> bool {
        let Some(stream) = self.stream(id) else {
            return false;
        };
        stream.lock().unsubscribed_history()
    }

    pub(in crate::host) fn working_directory(&self, id: TerminalId) -> Option<PathBuf> {
        let stream = self.stream(id)?;
        let guard = stream.lock();
        Some(guard.session.launch.recipe.working_directory.clone())
    }

    pub(in crate::host) fn provider(&self, id: TerminalId) -> Option<Provider> {
        let stream = self.stream(id)?;
        let guard = stream.lock();
        Some(guard.session.launch.provider)
    }

    pub(in crate::host) fn title(&self, id: TerminalId) -> Option<String> {
        let stream = self.stream(id)?;
        let guard = stream.lock();
        guard.handle.title()
    }

    pub(in crate::host) fn locate_info(
        &self,
        id: TerminalId,
    ) -> Option<(Provider, crate::model::LaunchRecipe, Option<String>)> {
        let stream = self.stream(id)?;
        let guard = stream.lock();
        Some((
            guard.session.launch.provider,
            guard.session.launch.recipe.clone(),
            guard
                .handle
                .session_id()
                .or_else(|| guard.session.launch.session_id.clone()),
        ))
    }

    pub(in crate::host) fn ids_matching_provider(
        &self,
        predicate: impl Fn(Provider) -> bool,
    ) -> std::collections::BTreeSet<TerminalId> {
        self.snapshot_streams()
            .into_iter()
            .filter_map(|(id, stream)| {
                let provider = stream.lock().session.launch.provider;
                predicate(provider).then_some(id)
            })
            .collect()
    }

    pub(in crate::host) fn active_handles(&self) -> Vec<(TerminalId, Provider, Handle)> {
        self.snapshot_streams()
            .into_iter()
            .filter_map(|(id, stream)| {
                let guard = stream.lock();
                (!guard.handle.is_completed())
                    .then(|| (id, guard.session.launch.provider, guard.handle.clone()))
            })
            .collect()
    }

    pub(in crate::host) fn running_provider_handles(&self) -> Vec<(TerminalId, Provider, Handle)> {
        self.snapshot_streams()
            .into_iter()
            .filter_map(|(id, stream)| {
                let guard = stream.lock();
                guard
                    .handle
                    .provider_running()
                    .then(|| (id, guard.session.launch.provider, guard.handle.clone()))
            })
            .collect()
    }

    /// The chats whose provider runs, each with what it was launched as.
    pub(in crate::host) fn running_sessions(
        &self,
    ) -> Vec<(TerminalId, crate::chat::Launch, Handle)> {
        self.snapshot_streams()
            .into_iter()
            .filter_map(|(id, stream)| {
                let guard = stream.lock();
                guard
                    .handle
                    .provider_running()
                    .then(|| (id, guard.session.launch.clone(), guard.handle.clone()))
            })
            .collect()
    }

    /// The chats whose helper process died while this daemon kept running.
    pub(in crate::host) fn lost_helpers(&self) -> Vec<TerminalId> {
        self.snapshot_streams()
            .into_iter()
            .filter_map(|(id, stream)| {
                let guard = stream.lock();
                (guard.handle.lost_helper() && !guard.handle.is_close_only()).then_some(id)
            })
            .collect()
    }

    pub(in crate::host) fn handle(&self, id: TerminalId) -> Option<Handle> {
        let stream = self.stream(id)?;
        let guard = stream.lock();
        Some(guard.handle.clone())
    }

    pub(in crate::host) fn provider_and_handle(
        &self,
        id: TerminalId,
    ) -> Option<(Provider, Handle)> {
        let stream = self.stream(id)?;
        let guard = stream.lock();
        Some((guard.session.launch.provider, guard.handle.clone()))
    }

    pub(in crate::host) fn availability(&self, id: TerminalId) -> super::Availability {
        let Some(handle) = self.handle(id) else {
            return super::Availability::Exited;
        };
        super::Availability::of(&handle, self.is_retiring(id))
    }

    pub(in crate::host) fn availability_and_handle(
        &self,
        id: TerminalId,
    ) -> Option<(super::Availability, Handle)> {
        let handle = self.handle(id)?;
        let availability = super::Availability::of(&handle, self.is_retiring(id));
        Some((availability, handle))
    }

    pub(in crate::host) fn live_availabilities(
        &self,
    ) -> Vec<(TerminalId, Handle, super::Availability)> {
        let retiring = self.retiring_providers.lock().clone();
        self.snapshot_streams()
            .into_iter()
            .filter_map(|(id, stream)| {
                let handle = stream.lock().handle.clone();
                let availability = super::Availability::of(&handle, retiring.contains(&id));
                (availability != super::Availability::Exited).then_some((id, handle, availability))
            })
            .collect()
    }

    pub(super) fn command_target(
        &self,
        client: ClientId,
        chat_id: TerminalId,
        reads_cache: bool,
    ) -> Result<(Handle, Provider), ProtocolError> {
        let stream = self
            .stream(chat_id)
            .ok_or_else(|| unavailable(crate::chat::failure::NOT_HOSTED))?;
        let guard = stream.lock();
        guard.require_attached(client)?;
        if reads_cache && !guard.is_visible_to(client) {
            return Err(super::error(crate::chat::failure::cache_read::HIDDEN));
        }
        Ok((guard.handle.clone(), guard.session.launch.provider))
    }

    pub(super) fn require_current_read_attachment(
        &self,
        client: ClientId,
        chat_id: TerminalId,
        handle: &Handle,
        changed: &str,
    ) -> Result<(), ProtocolError> {
        let stream = self
            .stream(chat_id)
            .ok_or_else(|| unavailable(crate::chat::failure::NOT_HOSTED))?;
        let guard = stream.lock();
        guard.require_attached(client)?;
        if !guard.handle.same_attachment(handle) || !guard.is_visible_to(client) {
            return Err(super::error(changed));
        }
        Ok(())
    }

    /// Returns `None` only when `chat_id` is not a live chat so the caller can
    /// fall back to `HostState::chat_handoffs`.
    pub(super) fn read_handle(
        &self,
        client: ClientId,
        chat_id: TerminalId,
    ) -> Option<Result<Handle, ProtocolError>> {
        self.read_handle_with_provider(client, chat_id)
            .map(|result| result.map(|(handle, _)| handle))
    }

    pub(super) fn read_handle_with_provider(
        &self,
        client: ClientId,
        chat_id: TerminalId,
    ) -> Option<Result<(Handle, Provider), ProtocolError>> {
        let stream = self.stream(chat_id)?;
        let guard = stream.lock();
        if let Err(err) = guard.require_attached(client) {
            return Some(Err(err));
        }
        if !guard.is_visible_to(client) {
            return Some(Err(super::error(
                "Hidden chat has no presentation stream; make it visible before reading",
            )));
        }
        Some(Ok((guard.handle.clone(), guard.session.launch.provider)))
    }

    /// Returns `None` only when `chat_id` is not a live chat so the caller can
    /// fall back to `HostState::chat_handoffs`.
    pub(super) fn set_visibility(
        &self,
        client: ClientId,
        chat_id: TerminalId,
        visible: bool,
    ) -> Option<Result<(), ProtocolError>> {
        let stream = self.stream(chat_id)?;
        let mut guard = stream.lock();
        Some(guard.set_visibility(client, visible))
    }

    /// Returns `None` only when `chat_id` is not a live chat so the caller can
    /// fall back to `HostState::chat_handoffs`.
    pub(super) fn detach_attached(
        &self,
        client: ClientId,
        chat_id: TerminalId,
    ) -> Option<Result<DetachOutcome, ProtocolError>> {
        let stream = self.stream(chat_id)?;
        let mut guard = stream.lock();
        if let Err(err) = guard.require_attached(client) {
            return Some(Err(err));
        }
        let recheck_history_readers = guard.detach(client);
        let has_subscribers = !guard.subscribers.is_empty();
        Some(Ok(DetachOutcome {
            recheck_history_readers,
            has_subscribers,
        }))
    }

    /// Returns `None` only when `chat_id` is not a live chat so the caller can
    /// fall back to `HostState::chat_handoffs`.
    pub(super) fn acknowledge(
        &self,
        client: ClientId,
        chat_id: TerminalId,
        epoch: u64,
    ) -> Option<Result<bool, ProtocolError>> {
        let stream = self.stream(chat_id)?;
        let mut guard = stream.lock();
        Some(guard.acknowledge(client, epoch))
    }

    /// Returns `None` only when `chat_id` is not a live chat so the caller can
    /// fall back to `HostState::chat_handoffs`.
    pub(super) fn require_attached(
        &self,
        client: ClientId,
        chat_id: TerminalId,
    ) -> Option<Result<(), ProtocolError>> {
        let stream = self.stream(chat_id)?;
        let guard = stream.lock();
        Some(guard.require_attached(client))
    }

    /// Broadcasts `message` to either visible subscribers (`visible_only`) or
    /// all subscribers of `stream`, resolving client queues from
    /// `SharedWatchers` without acquiring `HostMutex<HostState>`.
    pub(in crate::host) fn broadcast_stream(
        &self,
        stream: &ChatStream,
        visible_only: bool,
        message: ServerMessage,
    ) {
        if stream.subscribers.is_empty() {
            return;
        }
        let queues: Vec<_> = stream
            .subscribers
            .iter()
            .filter(|&(_, &visible)| visible || !visible_only)
            .filter_map(|(&client, _)| self.watchers.delivery(client))
            .collect();
        if queues.is_empty() {
            return;
        }
        publish(&self.proof, queues.iter().map(Arc::as_ref), || message);
    }

    /// Has every window that shows `chat_id` read it again.
    pub(super) fn announce_changed(&self, chat_id: TerminalId) {
        if let Some(stream) = self.stream(chat_id) {
            self.broadcast_stream(&stream.lock(), true, ServerMessage::ChatChanged { chat_id });
        }
    }

    pub(in crate::host) fn is_live_chat(&self, chat_id: TerminalId) -> bool {
        self.stream(chat_id)
            .is_some_and(|stream| stream.lock().is_live_chat())
    }
}

/// Authoritative map of hosted native chat records that keeps
/// [`SharedChatPresentation`] registered in lockstep on every insertion,
/// removal, or clear.
pub(in crate::host) struct ChatRecords {
    records: BTreeMap<TerminalId, Record>,
    presentation: SharedChatPresentation,
}

impl ChatRecords {
    pub(in crate::host) fn new(presentation: SharedChatPresentation) -> Self {
        Self {
            records: BTreeMap::new(),
            presentation,
        }
    }

    pub(in crate::host) fn insert(&mut self, id: TerminalId, record: Record) -> Option<Record> {
        self.presentation.register(id, Arc::clone(&record.stream));
        self.records.insert(id, record)
    }

    pub(in crate::host) fn remove(&mut self, id: &TerminalId) -> Option<Record> {
        self.presentation.unregister(*id);
        self.records.remove(id)
    }

    #[cfg(test)]
    pub(in crate::host) fn clear(&mut self) {
        self.presentation.clear();
        self.records.clear();
    }

    pub(in crate::host) fn get_mut(&mut self, id: &TerminalId) -> Option<&mut Record> {
        self.records.get_mut(id)
    }

    pub(in crate::host) fn values_mut(
        &mut self,
    ) -> std::collections::btree_map::ValuesMut<'_, TerminalId, Record> {
        self.records.values_mut()
    }
}

impl Deref for ChatRecords {
    type Target = BTreeMap<TerminalId, Record>;

    fn deref(&self) -> &Self::Target {
        &self.records
    }
}

impl<'a> IntoIterator for &'a ChatRecords {
    type Item = (&'a TerminalId, &'a Record);
    type IntoIter = std::collections::btree_map::Iter<'a, TerminalId, Record>;

    fn into_iter(self) -> Self::IntoIter {
        self.records.iter()
    }
}

impl<'a> IntoIterator for &'a mut ChatRecords {
    type Item = (&'a TerminalId, &'a mut Record);
    type IntoIter = std::collections::btree_map::IterMut<'a, TerminalId, Record>;

    fn into_iter(self) -> Self::IntoIter {
        self.records.iter_mut()
    }
}

/// Map wrapper around `HostState::retiring_providers` that mirrors membership
/// into [`SharedChatPresentation`] so `availability` queries never need
/// `HostMutex<HostState>`.
pub(in crate::host) struct RetiringProviders {
    entries: BTreeMap<TerminalId, Arc<super::capacity::provider_retirement::Completion>>,
    presentation: SharedChatPresentation,
}

impl RetiringProviders {
    pub(in crate::host) fn new(presentation: SharedChatPresentation) -> Self {
        Self {
            entries: BTreeMap::new(),
            presentation,
        }
    }

    pub(in crate::host) fn insert(
        &mut self,
        id: TerminalId,
        completion: Arc<super::capacity::provider_retirement::Completion>,
    ) -> Option<Arc<super::capacity::provider_retirement::Completion>> {
        self.presentation.mark_retiring(id);
        self.entries.insert(id, completion)
    }

    pub(in crate::host) fn remove(
        &mut self,
        id: &TerminalId,
    ) -> Option<Arc<super::capacity::provider_retirement::Completion>> {
        self.presentation.clear_retiring(*id);
        self.entries.remove(id)
    }
}

impl Deref for RetiringProviders {
    type Target = BTreeMap<TerminalId, Arc<super::capacity::provider_retirement::Completion>>;

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl Record {
    #[track_caller]
    pub(in crate::host) fn stream(&self) -> LeafGuard<'_, ChatStream> {
        self.stream.lock()
    }

    pub(in crate::host) fn session(&self) -> crate::chat::Session {
        self.stream().session.clone()
    }

    #[cfg(test)]
    pub(in crate::host) fn with_session_mut<R>(
        &mut self,
        f: impl FnOnce(&mut crate::chat::Session) -> R,
    ) -> R {
        f(&mut self.stream().session)
    }

    pub(in crate::host) fn set_terminal(
        &mut self,
        terminal: Option<Box<crate::model::TerminalSession>>,
    ) {
        self.stream().session.terminal = terminal;
    }

    pub(in crate::host) fn handle(&self) -> Handle {
        self.stream().handle.clone()
    }

    pub(in crate::host) fn execution_instance(&self) -> uuid::Uuid {
        self.stream().execution_instance
    }

    /// A parked chat or an ended one retained through a resume attempt.
    /// Neither needs closing again when its successor takes over.
    pub(in crate::host) fn awaits_successor(&self) -> bool {
        let stream = self.stream();
        stream.retired_for_resume || stream.handle.provider_parked()
    }

    pub(in crate::host) fn has_subscriber(&self, client: ClientId) -> bool {
        self.stream().subscribers.contains_key(&client)
    }

    pub(in crate::host) fn has_subscribers(&self) -> bool {
        !self.stream().subscribers.is_empty()
    }

    pub(in crate::host) fn any_visible(&self) -> bool {
        self.stream().any_visible()
    }

    pub(in crate::host) fn set_launch_session_id(&mut self, session_id: Option<String>) {
        self.stream().session.launch.session_id = session_id;
    }

    #[cfg(test)]
    pub(in crate::host) fn set_handle_for_test(&mut self, handle: Handle) {
        let mut stream = self.stream();
        stream.handle = handle;
        stream.provider_end_noted = false;
    }

    #[cfg(test)]
    pub(in crate::host) fn set_execution_instance_for_test(&mut self, instance: uuid::Uuid) {
        self.stream().execution_instance = instance;
    }

    #[cfg(test)]
    pub(in crate::host) fn set_session_for_test(&mut self, session: crate::chat::Session) {
        self.stream().session = session;
    }
}

#[cfg(test)]
mod detach_tests {
    use super::*;
    use crate::terminal_ipc::{ClientRequest, ServerResponse};

    #[test]
    fn chat_detach_does_not_block_on_host_mutex() {
        let host = crate::host::service::test_host();
        let client: ClientId = 1;
        let chat_id = TerminalId::new();
        let session = crate::chat::Session {
            id: chat_id,
            launch: crate::chat::Launch {
                provider: Provider::Claude,
                recipe: crate::model::LaunchRecipe::shell("/tmp".into()).unwrap(),
                session_id: None,
                draft_model: None,
            },
            proof: Some(host.proof().clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: crate::chat::NativeContinuity::ReconnectOnly,
        };
        let handle = Handle::fixture_waiting_remote();
        let execution_instance = uuid::Uuid::new_v4();
        let mut subscribers = BTreeMap::new();
        subscribers.insert(client, true);
        let stream = ChatStream::shared(
            handle.clone(),
            execution_instance,
            &session,
            subscribers,
            Default::default(),
        );
        {
            let mut state = host.lock().unwrap();
            state.register_client(client);
            state.chats.insert(
                chat_id,
                Record {
                    console_recipe: None,
                    paired_terminal: None,
                    source_process: None,
                    completion_observed: false,
                    stream,
                },
            );
        }
        host.held_followups().set_held(chat_id, client, true);

        // Hold HostMutex<HostState> while detaching via process_request.
        let _host_guard = host.lock().unwrap();
        let (response, _, _) = crate::host::client::process_request(
            &host,
            client,
            ClientRequest::ChatDetach { chat_id },
        )
        .expect("ChatDetach for a live chat must not acquire HostMutex");
        assert_eq!(response, ServerResponse::Detached);
        assert!(!host.held_followups().is_held(chat_id));
        assert!(
            host.chat_presentation()
                .detach_attached(client, chat_id)
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn queue_and_live_chat_reads_do_not_block_on_host_mutex() {
        let host = crate::host::service::test_host();
        let chat_id = TerminalId::new();
        let execution_instance = uuid::Uuid::new_v4();
        let client: ClientId = 7;
        let session = crate::chat::Session {
            id: chat_id,
            launch: crate::chat::Launch {
                provider: Provider::Claude,
                recipe: crate::model::LaunchRecipe::shell("/tmp".into()).unwrap(),
                session_id: Some("conv-leaf".into()),
                draft_model: None,
            },
            proof: Some(host.proof().clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: crate::chat::NativeContinuity::ReconnectOnly,
        };
        let handle = Handle::fixture_waiting_remote();
        let mut subscribers = BTreeMap::new();
        subscribers.insert(client, true);
        let stream = ChatStream::shared(
            handle.clone(),
            execution_instance,
            &session,
            subscribers,
            Default::default(),
        );
        {
            let mut state = host.lock().unwrap();
            state.register_client(client);
            state.chats.insert(
                chat_id,
                Record {
                    console_recipe: None,
                    paired_terminal: None,
                    source_process: None,
                    completion_observed: false,
                    stream,
                },
            );
            state.chat_added(chat_id);
        }

        // Hold HostMutex<HostState> across every leaf-locked read helper.
        let mut guard = host.lock().unwrap();
        assert!(host.chat_presentation().handle(chat_id).is_some());
        assert_eq!(
            super::super::commands::queue_recipient_scope(&host, &session).unwrap(),
            None
        );
        assert_eq!(
            super::super::commands::completed_queue_page(
                &host,
                client,
                &session,
                Some(execution_instance),
            )
            .unwrap(),
            None
        );
        assert_eq!(
            super::super::commands::retired_queue_attestation_page(&host, client, &session)
                .unwrap(),
            None
        );
        super::super::announce_exited_queues_after_attach(
            &host,
            client,
            &session,
            &session,
            execution_instance,
        );
        let live = host
            .chat_presentation()
            .live_chat_sessions([chat_id], TerminalId::new());
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].id, chat_id);

        // Flipping returning_terminal on Record reflects immediately in ChatStream.
        guard
            .chats
            .get_mut(&chat_id)
            .unwrap()
            .set_returning_terminal(true);
        assert!(
            host.chat_presentation()
                .live_chat_sessions([chat_id], TerminalId::new())
                .is_empty()
        );
    }

    #[test]
    fn pairing_terminal_updates_authoritative_session_for_snapshot_and_provider_checks() {
        let host = crate::host::service::test_host();
        let chat_id = TerminalId::new();
        let execution_instance = uuid::Uuid::new_v4();
        let session = crate::chat::Session {
            id: chat_id,
            launch: crate::chat::Launch {
                provider: Provider::Codex,
                recipe: crate::model::LaunchRecipe::shell("/tmp".into()).unwrap(),
                session_id: Some("codex-pair".into()),
                draft_model: None,
            },
            proof: Some(host.proof().clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: crate::chat::NativeContinuity::ReconnectOnly,
        };
        let handle = Handle::fixture_waiting_remote();
        let provider_process = handle
            .provider_process()
            .expect("fixture waiting remote handle must carry a live provider process");
        let other_terminal = TerminalId::new();
        let stream = ChatStream::shared(
            handle.clone(),
            execution_instance,
            &session,
            Default::default(),
            Default::default(),
        );
        {
            let mut state = host.lock().unwrap();
            state.chats.insert(
                chat_id,
                Record {
                    console_recipe: Some(crate::model::LaunchRecipe::shell("/tmp".into()).unwrap()),
                    paired_terminal: None,
                    source_process: None,
                    completion_observed: false,
                    stream,
                },
            );
            state.chat_added(chat_id);
        }

        // Before pairing, the chat is unpaired so hosts_other_live_native_provider
        // reports true for another terminal querying the same provider process.
        assert!(
            host.chat_presentation()
                .hosts_other_live_native_provider(other_terminal, &provider_process)
        );

        // Pair a CLI terminal after creation, matching the open-CLI-view and
        // agent-console-pairing paths.
        let paired_terminal = crate::model::TerminalSession {
            id: chat_id,
            launch: crate::model::LaunchRecipe::shell("/tmp".into()).unwrap(),
            continuity: crate::model::TerminalContinuity::RelaunchAvailable {
                recipe: crate::model::LaunchRecipe::shell("/tmp".into()).unwrap(),
                last_exit: None,
            },
            resume_hint: None,
            transcript_path: None,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
        };
        let updated_session = {
            let mut state = host.lock().unwrap();
            let record = state.chats.get_mut(&chat_id).unwrap();
            record.set_terminal(Some(Box::new(paired_terminal)));
            // Must not self-deadlock when reading session + checking console ownership.
            assert!(record.owns_execution_console());
            record.session()
        };
        assert!(updated_session.terminal.is_some());

        // Snapshot verification, session reads, and live-provider checks must
        // all see the paired terminal immediately, never a stale copy.
        assert_eq!(
            host.chat_presentation().session(chat_id),
            Some(updated_session.clone())
        );
        assert!(
            !host
                .chat_presentation()
                .hosts_other_live_native_provider(other_terminal, &provider_process),
            "paired terminal chat must no longer appear unpaired to hosts_other_live_native_provider"
        );
        host.chat_presentation()
            .verify_snapshot_attachment(&updated_session, &handle, execution_instance)
            .expect("verify_snapshot_attachment must accept the post-pairing session");
        assert!(
            host.chat_presentation()
                .verify_snapshot_attachment(&session, &handle, execution_instance)
                .is_err(),
            "stale unpaired session must no longer match after pairing"
        );

        // Unpairing must likewise reflect immediately in the single authoritative copy.
        let unpaired_session = {
            let mut state = host.lock().unwrap();
            let record = state.chats.get_mut(&chat_id).unwrap();
            record.set_terminal(None);
            assert!(!record.owns_execution_console());
            record.session()
        };
        assert!(unpaired_session.terminal.is_none());
        assert!(
            host.chat_presentation()
                .hosts_other_live_native_provider(other_terminal, &provider_process),
            "unpaired chat must again match hosts_other_live_native_provider"
        );
        host.chat_presentation()
            .verify_snapshot_attachment(&unpaired_session, &handle, execution_instance)
            .expect("verify_snapshot_attachment must accept the unpaired session");
    }
}
