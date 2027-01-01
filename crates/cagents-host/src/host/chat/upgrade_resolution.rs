//! Connection-scoped evidence for the Resolve -> Attach recovery handshake.
//!
//! A descriptor names a conversation, not a particular provider attachment.
//! Preserve the exact attachment across both requests, and leave a spent marker
//! after every failed or consumed attempt. Retrying requires a new resolution.

use super::*;

const LIFETIME: Duration = Duration::from_secs(70);

#[cfg(test)]
thread_local! {
    static AFTER_SNAPSHOT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) struct SnapshotHook(std::marker::PhantomData<std::rc::Rc<()>>);

#[cfg(test)]
impl Drop for SnapshotHook {
    fn drop(&mut self) {
        AFTER_SNAPSHOT.with(|slot| slot.borrow_mut().take());
    }
}

#[cfg(test)]
pub(super) fn after_snapshot_for_test(action: impl FnOnce() + 'static) -> SnapshotHook {
    AFTER_SNAPSHOT.with(|slot| {
        assert!(slot.borrow().is_none(), "snapshot hook already owned");
        *slot.borrow_mut() = Some(Box::new(action));
    });
    SnapshotHook(std::marker::PhantomData)
}

#[cfg(test)]
pub(super) fn expire_for_test(host: &SharedHost, client: ClientId) {
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    let expires = match state.chat_resolutions.get_mut(&client) {
        Some(Attempt::Ready(grant)) => &mut grant.expires,
        Some(Attempt::History { expires, .. }) => expires,
        _ => panic!("expiry fixture requires an actual resolved grant"),
    };
    *expires = Instant::now() - Duration::from_secs(1);
}

pub(in crate::host) enum Attempt {
    Ready(Box<Grant>),
    History {
        attempt: uuid::Uuid,
        chat: TerminalId,
        execution: uuid::Uuid,
        expires: Instant,
    },
    Spent(uuid::Uuid),
    RestartRefused(Box<RestartRefusal>),
}

impl Attempt {
    fn id(&self) -> uuid::Uuid {
        match self {
            Self::Ready(grant) => grant.attempt,
            Self::History { attempt, .. } => *attempt,
            Self::Spent(id) => *id,
            Self::RestartRefused(refusal) => refusal.attempt,
        }
    }

    pub(super) fn pins_history(&self, id: TerminalId, instance: uuid::Uuid, now: Instant) -> bool {
        matches!(self, Self::History { chat, execution, expires, .. }
            if *chat == id && *execution == instance && now < *expires)
    }

    pub(super) fn history_expiry(&self) -> Option<Instant> {
        match self {
            Self::History { expires, .. } => Some(*expires),
            _ => None,
        }
    }

    pub(in crate::host) fn is_history(&self) -> bool {
        matches!(self, Self::History { .. })
    }
}

pub(in crate::host) struct RestartRefusal {
    attempt: uuid::Uuid,
    source: Session,
    error: ProtocolError,
}

/// Older windows can follow a failed Resolve with Start on the same stream.
/// Only the exact attempted conversation gets that failure back.
pub(super) fn restart_refusal(
    state: &HostState,
    client: ClientId,
    session: &Session,
) -> Option<ProtocolError> {
    let Attempt::RestartRefused(refusal) = state.chat_resolutions.get(&client)? else {
        return None;
    };
    let mut source = refusal.source.clone();
    source.proof = Some(state.proof().clone());
    (source == *session).then(|| refusal.error.clone())
}

pub(super) fn expects_stopped_prepare(
    state: &HostState,
    client: ClientId,
    source: &Session,
) -> bool {
    matches!(
        state.chat_resolutions.get(&client),
        Some(Attempt::RestartRefused(refusal))
            if refusal.source == *source
                && refusal.error.code == ProtocolErrorCode::TerminalNotFound
                && matches!(source.native_continuity, chat::NativeContinuity::Durable { .. })
    )
}

pub(in crate::host) struct Grant {
    attempt: uuid::Uuid,
    /// What the helper is to know as its own.
    issued: Session,
    resolved: Session,
    record: Session,
    handle: Handle,
    execution_instance: uuid::Uuid,
    proof: HostSessionProof,
    expires: Instant,
}

impl Grant {
    fn current(&self, state: &HostState, client: ClientId) -> bool {
        !state.shutting_down()
            && Instant::now() < self.expires
            && state.clients.contains_key(&client)
            && state.proof() == &self.proof
            && state
                .chat_resolutions
                .get(&client)
                .is_some_and(|attempt| attempt.id() == self.attempt)
            && state.chats.get(&self.record.id).is_some_and(|record| {
                record.session() == self.record
                    && record.execution_instance() == self.execution_instance
                    && record.handle().same_attachment(&self.handle)
            })
    }

    fn resolve_actor(&self) -> Result<Session, ProtocolError> {
        // This always performs an epoch-authenticated RPC. Inspection and
        // cached final snapshots cannot certify a current attachment.
        let resolved = self
            .handle
            .resolve_retained_source(&self.issued)
            .map_err(retryable_unavailable)?;
        let mut expected = self.record.clone();
        expected.launch.session_id = resolved.launch.session_id.clone();
        expected.native_continuity = resolved.native_continuity.clone();
        if resolved != expected
            || resolved.proof.as_ref() != Some(&self.proof)
            || !resolved.native_continuity.is_supported_retained_actor()
        {
            return Err(unavailable(
                "The retained helper changed its exact published recovery descriptor",
            ));
        }
        Ok(resolved)
    }
}

pub(in crate::host) fn resolve(
    host: &SharedHost,
    client: ClientId,
    source: &Session,
) -> Result<Session, ProtocolError> {
    resolve_with_policy(host, client, source, MissingProvider::Reconnect)
        .inspect_err(|refusal| log_refusal(source, refusal))
}

pub(in crate::host) fn resolve_existing(
    host: &SharedHost,
    client: ClientId,
    source: &Session,
) -> Result<Session, ProtocolError> {
    resolve_with_policy(host, client, source, MissingProvider::LeaveStopped)
        .inspect_err(|refusal| log_refusal(source, refusal))
}

/// Logs the kind of refusal: its words can name a folder or an account.
fn log_refusal(source: &Session, refusal: &ProtocolError) {
    tracing::warn!(
        name: "chat_resolve_refused",
        chat = %source.id,
        provider = ?source.launch.provider,
        code = ?refusal.code,
        retryable = refusal.retryable,
        "a chat from before the daemon started was not found again"
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MissingProvider {
    Reconnect,
    LeaveStopped,
}

/// How long a finished run waits for what keeps its transcript from opening
/// but passes by itself: another window opening it, or an account operation.
const FINISHED_RUN_WAIT: Duration = Duration::from_secs(2);

/// Opens a finished automation run as its saved transcript. False when
/// `source` is no such run.
///
/// A window takes most refusals for leave to resume the conversation, which
/// here would start a provider nobody asked for and mark an unread result
/// read. `TerminalNotFound` with a retry instead says the conversation
/// stopped, and only the person starts it again.
fn open_finished_run(host: &SharedHost, source: &Session) -> Result<bool, ProtocolError> {
    let deadline = Instant::now() + FINISHED_RUN_WAIT;
    let mut again = true;
    loop {
        let failure = match super::capacity::restore_automation_history(host, 0, source) {
            Ok(opened) => return Ok(opened.is_some()),
            Err(failure) => failure,
        };
        let opening = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state.chats.contains_key(&source.id) {
                return Ok(true);
            }
            state.chat_spawning.contains_key(&source.id)
        };
        let finished = super::super::agent_execution::registry(host)
            .map_err(retryable_unavailable)?
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .stopped_automation_history(source)
            .map_err(retryable_unavailable)?;
        if finished.is_none() {
            return Ok(false);
        }
        // What refused it may have passed since, so any failure that can pass
        // gets one more try.
        let passes = failure.retryable
            && (std::mem::take(&mut again)
                || opening
                || super::super::account_lifecycle::ensure_idle(host).is_err());
        if !passes || Instant::now() >= deadline {
            tracing::warn!(chat = %source.id, code = ?failure.code, error = %failure.message, "a finished run did not open from its transcript");
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalNotFound,
                format!(
                    "This run finished, but its transcript could not be opened. {}",
                    failure.message
                ),
                true,
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Opens a chat whose provider ran in the service that an update ended: the
/// person didn't stop it, so it comes back by itself. Nothing is sent to it.
/// False when `source` is no such chat.
///
/// Where that fails, its window offers to reopen it, as it does for a chat that
/// stopped for another reason.
fn open_ended_with_update(host: &SharedHost, source: &Session) -> Result<bool, ProtocolError> {
    let proof = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if !state.ended_with_update.contains(&source.id) {
            return Ok(false);
        }
        state.proof().clone()
    };
    // After a restart of the computer, chats come back as that finds them.
    if super::native_recovery::lost_daemon_chat(host, source, &proof)
        .and_then(|held| held.proof)
        .is_none_or(|ended| ended.boot_id != proof.boot_id)
    {
        return Ok(false);
    }
    super::super::agent_execution::reopen_for_window(host, source).map_err(|reason| {
        tracing::warn!(chat = %source.id, %reason, "a chat that ended with an update did not open again");
        ProtocolError::new(
            ProtocolErrorCode::TerminalNotFound,
            format!("This conversation stopped when the background service disconnected, and did not open again. {reason}"),
            true,
        )
    })
}

fn resolve_with_policy(
    host: &SharedHost,
    client: ClientId,
    source: &Session,
    missing_provider: MissingProvider,
) -> Result<Session, ProtocolError> {
    let attempt = uuid::Uuid::new_v4();
    {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if !state.clients.contains_key(&client) {
            return Err(error("Native recovery requires a registered connection"));
        }
        // Invalidate first, including when source admission or the RPC fails.
        // One slot per registered connection bounds both handles and markers.
        let previous = state
            .chat_resolutions
            .insert(client, Attempt::Spent(attempt));
        if previous.as_ref().is_some_and(Attempt::is_history) {
            state.recheck_history_readers();
        }
    }
    // Startup discovery can miss an unvisited retained owner. Resolve its
    // exact issued source through ordinary authenticated adoption before
    // asking for lineage. A missing holder only permits a new writer through
    // the separately authenticated managed Codex recovery below.
    let (missing, cleanup) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        (
            !state.chats.contains_key(&source.id),
            state
                .chats
                .get(&source.id)
                .is_some_and(|record| record.handle().is_close_only()),
        )
    };
    if cleanup {
        super::retained_actor::recover_cleanup_attachment_for_start(host, source)
            .map_err(setup_error)?;
    }
    if missing
        && crate::upgrade::floor::load().is_ok_and(|ledger| ledger.resume_source(source).is_some())
    {
        super::floor_history::recover(host, source).map_err(unavailable)?;
    } else if missing && !open_finished_run(host, source)? && !open_ended_with_update(host, source)?
    {
        // Client zero is the existing unattached startup-adoption mode.
        // Resolve must not subscribe this connection before its Attach.
        if let Err(native_error) =
            super::native_recovery::restore_without_snapshot_for_start(host, source)
        {
            let stopped = matches!(
                source.native_continuity,
                chat::NativeContinuity::Durable { .. }
            ) && super::codex_reconnect::can_reopen_saved_chat(host, source);
            if source.is_saved_claude_history() {
                super::capacity::recover_saved_history(host, source)?;
            } else if stopped
                || (missing_provider == MissingProvider::LeaveStopped && native_error.retryable)
            {
                // A holder's record can survive its process. Offer Reopen
                // only once the saved binding and absence are both proven.
                if stopped
                    || (native_error.code == ProtocolErrorCode::TerminalUnavailable
                        && (super::codex_reconnect::can_reopen_saved_chat(host, source)
                            || super::retained_resume::ended_saved_chat(host, source)))
                {
                    let error = ProtocolError::new(
                        ProtocolErrorCode::TerminalNotFound,
                        "This conversation stopped when the background service disconnected. Nothing was resent.",
                        true,
                    );
                    if stopped {
                        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                        if matches!(state.chat_resolutions.get(&client), Some(Attempt::Spent(id)) if *id == attempt)
                        {
                            state.chat_resolutions.insert(
                                client,
                                Attempt::RestartRefused(Box::new(RestartRefusal {
                                    attempt,
                                    source: source.clone(),
                                    error: error.clone(),
                                })),
                            );
                        }
                    }
                    return Err(error);
                }
                return Err(native_error);
            } else if !native_error.retryable {
                return Err(native_error);
            } else {
                match super::codex_reconnect::restore(host, source, OPENING_SAVED) {
                    Ok(true) => {}
                    Ok(false) => return Err(native_error),
                    Err(error) => {
                        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                        if matches!(state.chat_resolutions.get(&client), Some(Attempt::Spent(id)) if *id == attempt)
                        {
                            state.chat_resolutions.insert(
                                client,
                                Attempt::RestartRefused(Box::new(RestartRefusal {
                                    attempt,
                                    source: source.clone(),
                                    error: error.clone(),
                                })),
                            );
                        }
                        return Err(error);
                    }
                }
            }
        }
    }
    if source.is_saved_claude_history() {
        super::capacity::register_saved_history_alias(host, source)?;
    }
    let resolved = super::resolve_upgrade(host, source)?;
    let mut grant = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state
            .chats
            .get(&source.id)
            .ok_or_else(|| retryable_unavailable("Resolved native actor is no longer hosted"))?;
        if record.handle().actor_identity().is_none() {
            // Existing local/Codex resolution keeps its ordinary attachment
            // contract. It cannot mint the retained-Claude transition witness.
            if resolved.native_continuity.is_retained_actor() {
                return Err(retryable_unavailable(
                    "Retained recovery lost its exact remote actor",
                ));
            }
            if record.handle().is_read_only_history() {
                if state.chat_spawning.contains_key(&source.id) {
                    return Err(retryable_unavailable(
                        "Native history ownership is changing; retry after the transition finishes",
                    ));
                }
                let execution = record.execution_instance();
                state.chat_resolutions.insert(
                    client,
                    Attempt::History {
                        attempt,
                        chat: source.id,
                        execution,
                        expires: Instant::now() + LIFETIME,
                    },
                );
                state.recheck_history_readers();
            } else {
                state.chat_resolutions.remove(&client);
            }
            return Ok(resolved);
        }
        if super::keeps_ended(&record.handle()) {
            // Its helper vouches only for a live attachment, so asking it would
            // refuse this chat for as long as the helper stays. The source was
            // matched above and there is no agent to reach: the chat opens like
            // any other ended one, and a message continues it.
            state.chat_resolutions.remove(&client);
            return Ok(resolved);
        }
        let session = record.session();
        // A daemon that ran the provider itself issued `source` before there
        // was a helper to know it. That it names this chat is settled above.
        let before_helper = super::ran_in_daemon(source.launch.provider)
            && !source.native_continuity.retains_provider();
        Grant {
            attempt,
            issued: if before_helper {
                session.clone()
            } else {
                source.clone()
            },
            resolved,
            record: session,
            handle: record.handle(),
            execution_instance: record.execution_instance(),
            proof: state.proof().clone(),
            expires: Instant::now() + LIFETIME,
        }
    };
    grant.resolved = grant.resolve_actor()?;
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    if !grant.current(&state, client) {
        return Err(retryable_unavailable(
            "The native actor changed while resolving its exact recovery source",
        ));
    }
    let resolved = grant.resolved.clone();
    state
        .chat_resolutions
        .insert(client, Attempt::Ready(Box::new(grant)));
    Ok(resolved)
}

/// Ordinary fresh/History attachments have no attempt and keep their existing
/// path. Once this connection resolves a recovery, every Attach consumes that
/// attempt before validation; no failure can fall through to ordinary Attach.
pub(in crate::host) fn attach(
    host: &SharedHost,
    client: ClientId,
    requested: &Session,
) -> Result<Option<ServerResponse>, ProtocolError> {
    let (grant, newly_subscribed) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(attempt) = state.chat_resolutions.get_mut(&client) else {
            return Ok(None);
        };
        if attempt.is_history() {
            // The shared request gate covers the ordinary Attach path below.
            // Retirement cannot observe the pin gone before subscription.
            state.chat_resolutions.remove(&client);
            state.recheck_history_readers();
            return Ok(None);
        }
        let id = attempt.id();
        let Attempt::Ready(grant) = std::mem::replace(attempt, Attempt::Spent(id)) else {
            return Err(retryable_unavailable(
                "Native recovery attempt is spent; resolve again",
            ));
        };
        if requested != &grant.resolved {
            return Err(unavailable(
                "Native recovery attachment no longer matches its exact resolved actor",
            ));
        }
        if !grant.current(&state, client) {
            return Err(retryable_unavailable(
                "Native recovery attachment no longer matches its exact resolved actor",
            ));
        }
        let record = state
            .chats
            .get_mut(&grant.record.id)
            .expect("checked actor");
        let newly_subscribed = record.stream().subscribe(client);
        (grant, newly_subscribed)
    };
    let mut subscription = ProvisionalSubscription {
        host,
        client,
        grant: &grant,
        rollback: newly_subscribed,
    };
    let response = super::installed_session_snapshot(
        &host.services().sandbox_approvals(),
        &grant.record,
        &grant.handle,
    )
    .map_err(retryable_unavailable)?;
    #[cfg(test)]
    if let Some(action) = AFTER_SNAPSHOT.with(|slot| slot.borrow_mut().take()) {
        // A test-owned cutpoint, outside HostLock and without production state.
        action();
    }
    let ServerResponse::ChatAttached { session, snapshot } = &response else {
        unreachable!("session_snapshot returns ChatAttached")
    };
    if session != &grant.resolved || snapshot.session_id != grant.resolved.launch.session_id {
        return Err(retryable_unavailable(
            "Native recovery snapshot changed the exact resolved conversation",
        ));
    }
    // Hydration may use a final-snapshot cache. Reauthenticate the captured
    // epoch and exact issued lineage after it, outside the HOST lock.
    if grant.resolve_actor()? != grant.resolved {
        return Err(retryable_unavailable(
            "Native recovery lineage changed while its snapshot was loading",
        ));
    }
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    if !grant.current(&state, client) {
        return Err(retryable_unavailable(
            "Native recovery attachment changed while its snapshot was loading",
        ));
    }
    state.sync_claude_settings_watch(grant.record.id);
    subscription.rollback = false;
    Ok(Some(response))
}

struct ProvisionalSubscription<'a> {
    host: &'a SharedHost,
    client: ClientId,
    grant: &'a Grant,
    rollback: bool,
}

impl Drop for ProvisionalSubscription<'_> {
    fn drop(&mut self) {
        if !self.rollback {
            return;
        }
        let mut state = self.host.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(record) = state.chats.get_mut(&self.grant.record.id)
            && record.execution_instance() == self.grant.execution_instance
            && record.handle().same_attachment(&self.grant.handle)
        {
            {
                let mut stream = record.stream();
                stream.subscribers.remove(&self.client);
                stream.observations.remove(&self.client);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BootId, HostIncarnation, HostSessionId, LaunchRecipe};

    struct ScriptedFixture {
        host: SharedHost,
        helper: chat::runtime::ScriptedHelper,
        source: Session,
        current: Session,
        _root: tempfile::TempDir,
    }

    impl ScriptedFixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let previous_proof = HostSessionProof {
                boot_id: BootId::new("upgrade-resolution-boot"),
                host_session_id: HostSessionId::new("upgrade-resolution-host"),
                host_incarnation: HostIncarnation::new("previous"),
            };
            let current_proof = HostSessionProof {
                host_incarnation: HostIncarnation::new("current"),
                ..previous_proof.clone()
            };
            let chat_id = TerminalId::new();
            let recipe = LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: root.path().to_path_buf(),
                environment: BTreeMap::from([(
                    "CLAUDE_CONFIG_DIR".into(),
                    root.path().join(".claude").to_string_lossy().into_owned(),
                )]),
                unset_environment: Default::default(),
            };
            let source = Session {
                id: chat_id,
                launch: chat::Launch {
                    provider: Provider::Claude,
                    recipe,
                    session_id: None,
                    draft_model: None,
                },
                proof: Some(previous_proof),
                terminal: None,
                owned_codex_listener: None,
                native_continuity: chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
            };
            let mut current = source.clone();
            current.proof = Some(current_proof.clone());
            let (handle, helper) =
                Handle::fixture_scripted(&current, Err("fixture has no account".into()));
            let instance = handle.actor_identity().unwrap().instance;
            let mut state = HostState::new(current_proof);
            state.register_client(1);
            let stream = crate::host::chat::presentation::ChatStream::shared(
                handle,
                instance,
                &current,
                BTreeMap::new(),
                BTreeMap::new(),
            );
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
            state.upgrade_chats.insert(
                chat_id,
                vec![crate::upgrade::handoff::ChatSource {
                    source: source.clone(),
                    launch: source.launch.clone(),
                }],
            );
            let host = Arc::new(HostLock::new(state));
            Self {
                host,
                helper,
                source,
                current,
                _root: root,
            }
        }

        fn session_with_id(&self, id: Option<String>) -> Session {
            let mut session = self.current.clone();
            session.launch.session_id = id;
            session
        }

        fn set_snapshot(&self, id: Option<String>) {
            self.helper.script.lock().unwrap().snapshot = Some(chat::Snapshot {
                ready: true,
                session_id: id,
                native_continuity: chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
                ..Default::default()
            });
        }

        fn resolve_reply(&self, reply: &Session) -> Result<Session, ProtocolError> {
            let pending = self.helper.hold_next_json("resolve_source");
            let encoded = serde_json::to_value(reply).unwrap();
            thread::scope(|scope| {
                let task = scope.spawn(|| resolve(&self.host, 1, &self.source));
                pending
                    .recv_timeout(crate::test_timing::EVENTUALLY)
                    .expect("resolve_source RPC did not arrive")
                    .send(encoded)
                    .unwrap();
                task.join().unwrap()
            })
        }

        fn attach_reply(
            &self,
            requested: &Session,
            reply: &Session,
        ) -> Result<Option<ServerResponse>, ProtocolError> {
            let pending = self.helper.hold_next_json("resolve_source");
            let encoded = serde_json::to_value(reply).unwrap();
            thread::scope(|scope| {
                let task = scope.spawn(|| attach(&self.host, 1, requested));
                pending
                    .recv_timeout(crate::test_timing::EVENTUALLY)
                    .expect("post-snapshot resolve_source RPC did not arrive")
                    .send(encoded)
                    .unwrap();
                task.join().unwrap()
            })
        }

        fn is_spent(&self) -> bool {
            matches!(
                self.host.lock().unwrap().chat_resolutions.get(&1),
                Some(Attempt::Spent(_))
            )
        }

        fn is_subscribed(&self) -> bool {
            self.host.lock().unwrap().chats[&self.source.id].has_subscriber(1)
        }
    }

    #[test]
    fn snapshot_identity_confirmation_between_resolve_and_attach_is_retryable() {
        let fixture = ScriptedFixture::new();
        let unnamed = fixture.session_with_id(None);
        let resolved = fixture.resolve_reply(&unnamed).unwrap();
        assert_eq!(resolved, unnamed);

        // Live provider confirms its conversation ID before Attach reads its snapshot.
        let confirmed_id = uuid::Uuid::new_v4().to_string();
        fixture.set_snapshot(Some(confirmed_id.clone()));
        let refused = attach(&fixture.host, 1, &resolved).unwrap_err();
        assert_eq!(refused.code, ProtocolErrorCode::TerminalUnavailable);
        assert!(
            refused.retryable,
            "live identity confirmation must stay retryable: {refused:?}"
        );
        assert!(fixture.is_spent());
        assert!(!fixture.is_subscribed());

        // Retrying Resolve -> Attach picks up the confirmed conversation and succeeds.
        let confirmed = fixture.session_with_id(Some(confirmed_id));
        let retried = fixture.resolve_reply(&confirmed).unwrap();
        assert_eq!(retried, confirmed);
        let attached = fixture.attach_reply(&retried, &confirmed).unwrap();
        assert!(matches!(
            attached,
            Some(ServerResponse::ChatAttached { session, .. }) if session == confirmed
        ));
        assert!(fixture.is_subscribed());
    }

    #[test]
    fn live_transitions_during_resolve_and_attach_are_retryable_while_client_mismatch_is_not() {
        // 1. Live provider resets its conversation after snapshot, before post-snapshot recheck.
        let fixture = ScriptedFixture::new();
        let id_a = uuid::Uuid::new_v4().to_string();
        let id_b = uuid::Uuid::new_v4().to_string();
        let session_a = fixture.session_with_id(Some(id_a.clone()));
        let session_b = fixture.session_with_id(Some(id_b));
        let resolved = fixture.resolve_reply(&session_a).unwrap();
        fixture.set_snapshot(Some(id_a));
        let refused = fixture.attach_reply(&resolved, &session_b).unwrap_err();
        assert_eq!(refused.code, ProtocolErrorCode::TerminalUnavailable);
        assert!(
            refused.retryable,
            "live reset during snapshot must stay retryable: {refused:?}"
        );
        assert!(fixture.is_spent());
        assert!(!fixture.is_subscribed());

        // 2. Host binding changes while the snapshot is loading.
        let fixture = ScriptedFixture::new();
        let session = fixture.session_with_id(None);
        let resolved = fixture.resolve_reply(&session).unwrap();
        fixture.set_snapshot(None);
        let pending = fixture.helper.hold_next_json("resolve_source");
        let encoded = serde_json::to_value(&session).unwrap();
        let host = Arc::clone(&fixture.host);
        let chat_id = fixture.source.id;
        let refused = thread::scope(|scope| {
            let task = scope.spawn(|| {
                let _hook = after_snapshot_for_test(move || {
                    host.lock()
                        .unwrap()
                        .chats
                        .get_mut(&chat_id)
                        .unwrap()
                        .set_execution_instance_for_test(uuid::Uuid::new_v4());
                });
                attach(&fixture.host, 1, &resolved)
            });
            pending
                .recv_timeout(crate::test_timing::EVENTUALLY)
                .expect("post-snapshot resolve_source RPC did not arrive")
                .send(encoded)
                .unwrap();
            task.join().unwrap()
        })
        .unwrap_err();
        assert_eq!(refused.code, ProtocolErrorCode::TerminalUnavailable);
        assert!(
            refused.retryable,
            "host binding transition during snapshot must stay retryable: {refused:?}"
        );
        assert!(fixture.is_spent());

        // 3. Host binding changes while resolve waits on the helper RPC.
        let fixture = ScriptedFixture::new();
        let session = fixture.session_with_id(None);
        let pending = fixture.helper.hold_next_json("resolve_source");
        let encoded = serde_json::to_value(&session).unwrap();
        let refused = thread::scope(|scope| {
            let task = scope.spawn(|| resolve(&fixture.host, 1, &fixture.source));
            let reply = pending
                .recv_timeout(crate::test_timing::EVENTUALLY)
                .expect("resolve_source RPC did not arrive");
            fixture
                .host
                .lock()
                .unwrap()
                .chats
                .get_mut(&fixture.source.id)
                .unwrap()
                .set_execution_instance_for_test(uuid::Uuid::new_v4());
            reply.send(encoded).unwrap();
            task.join().unwrap()
        })
        .unwrap_err();
        assert_eq!(refused.code, ProtocolErrorCode::TerminalUnavailable);
        assert!(
            refused.retryable,
            "host binding transition during resolve must stay retryable: {refused:?}"
        );
        assert!(fixture.is_spent());
        assert!(!fixture.is_subscribed());

        // 4. A mismatched client Attach descriptor remains non-retryable.
        let fixture = ScriptedFixture::new();
        let session = fixture.session_with_id(None);
        let mut wrong = fixture.resolve_reply(&session).unwrap();
        wrong
            .launch
            .recipe
            .arguments
            .push("--wrong-client-request".into());
        let refused = attach(&fixture.host, 1, &wrong).unwrap_err();
        assert_eq!(refused.code, ProtocolErrorCode::TerminalUnavailable);
        assert!(
            !refused.retryable,
            "mismatched client request must remain non-retryable: {refused:?}"
        );
        assert!(fixture.is_spent());
        assert!(!fixture.is_subscribed());
    }
}
