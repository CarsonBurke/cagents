use super::*;

pub(super) struct AccountSwitchReservation {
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
pub(super) struct AdmittedSwitch {
    original: CloseTarget,
    reservation: AccountSwitchReservation,
    history: crate::account::handoff::Staged,
}

#[derive(Clone)]
pub(in crate::host) struct DirectResume {
    pub(super) source: Session,
    pub(super) execution: ResumeExecution,
    /// The last policy confirmed by the stopped ACP provider, when known.
    pub(super) permission_mode: Option<String>,
    pub(super) login_refusal: bool,
    pub(super) parked_settings: Option<ParkedSettings>,
    pub(super) pane: Option<crate::terminal_ipc::PaneResumeOrigin>,
}

#[derive(Clone)]
pub(super) struct ParkedSettings {
    pub(super) model: Option<String>,
    pub(super) reasoning: Option<String>,
}

impl ParkedSettings {
    pub(super) fn matches(&self, snapshot: &chat::Snapshot) -> bool {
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
pub(super) enum ResumeExecution {
    Stopped(uuid::Uuid),
    Reopened(uuid::Uuid),
}

pub(super) fn terminal_handoff_source_closed(provider: Provider) -> ProtocolError {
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
pub(super) fn check_antigravity_terminal_permissions(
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
pub(super) fn admit_account_recovery(
    host: &SharedHost,
    source: &Session,
    replacement: &Session,
    automatic: bool,
) -> Result<Option<AdmittedSwitch>, ProtocolError> {
    // A window may have dispatched this request before learning about the hold.
    // Check before staging history or closing the original actor.
    if crate::host::workspace_reopening(host) {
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
            || record.handle().confirmed_session_id() != source.launch.session_id
            || record.returning_terminal()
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

pub(super) fn recover_account(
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
        let detached = crate::host::agent_execution::detached_work_on_close(host, source.id);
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
            record.session().launch.provider != source.launch.provider
                || record.session().launch.recipe != source.launch.recipe
                || record.handle().session_id() != source.launch.session_id
        }) {
            return Err(error(
                "The original hosted conversation changed before account recovery",
            ));
        }
        if (!automatic && state.chat_spawning.contains_key(&source.id))
            || state
                .chats
                .get(&source.id)
                .is_some_and(|record| record.handle().owns_work())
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
    let _succession = if let Ok(registry) = crate::host::agent_execution::registry(host) {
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
        .handle()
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
        if !record.handle().same_actor(&handle)
            || !chat::is_account_recovery(&source, &record.session())
        {
            return Err(error(
                "The account recovery candidate changed before confirmation",
            ));
        }
        let attachment = (
            record.session(),
            record.handle(),
            record.execution_instance(),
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
        if state.shutting_down()
            || state.chat_handoffs.contains_key(&source.id)
            || state.chat_spawning.contains_key(&source.id)
            || state.native_closing.contains_key(&source.id)
        {
            return Err(retryable_unavailable(
                "The original conversation is changing. Try again when it settles.",
            ));
        }
        let record = state.chats.get(&source.id).ok_or_else(changed)?;
        let execution = if record.handle().is_completed() {
            ResumeExecution::Stopped(record.execution_instance())
        } else {
            ResumeExecution::Reopened(record.execution_instance())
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
        let confirmed = record.handle().confirmed_session_id();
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
            || record.returning_terminal()
            || record.handle().actor_identity().is_some()
            || record.handle().is_read_only_history()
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
            state.sync_claude_settings_watch(source.id);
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
        crate::host::agent_execution::follow_restart(host, session);
    }
    Ok(response)
}

pub(super) fn require_direct_resume_pane(
    host: &SharedHost,
    pane: &crate::terminal_ipc::PaneResumeOrigin,
) -> Result<(), ProtocolError> {
    crate::host::workspace::writer(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .require_open_pane_resume_origin(pane)
        .map_err(retryable_unavailable)
}

pub(super) fn confirm_reopened_conversation(
    host: &SharedHost,
    handle: &Handle,
    session: &Session,
) -> Result<(), ProtocolError> {
    let cancelled = || {
        crate::daemon::termination_requested()
            || host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .shutting_down()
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

pub(super) fn require_codex_idle_policy(
    original: &Handle,
    successor: &Handle,
) -> Result<(), ProtocolError> {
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

pub(super) fn direct_resume_source_matches(expected: &Session, source: &Session) -> bool {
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

pub(super) fn parked_direct_resume(state: &HostState, source: &Session) -> Option<DirectResume> {
    let record = state.chats.get(&source.id)?;
    if source.proof.as_ref() != Some(state.proof())
        || !direct_resume_source_matches(&record.current_session(), source)
        || source.launch.session_id.is_none()
        || source.terminal.is_some()
        || record.paired_terminal.is_some()
        || record.returning_terminal()
        || !record.handle().provider_parked()
        || record.handle().failure().is_some()
        || record.handle().launch_account_scope().is_err()
    {
        return None;
    }
    let permission_mode = match source.launch.provider {
        Provider::Antigravity => Some(
            record
                .handle()
                .stopped_antigravity_policy()?
                .mode()
                .to_owned(),
        ),
        Provider::Codex
            if cfg!(target_os = "linux")
                && source.owns_codex_listener()
                && record.handle().codex_idle_policy().is_some() =>
        {
            None
        }
        _ => return None,
    };
    let (model, reasoning) = record.handle().local_model_settings()?;
    Some(DirectResume {
        source: source.clone(),
        execution: ResumeExecution::Stopped(record.execution_instance()),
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

pub(super) fn require_codex_resume_environment(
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
pub(super) fn parked_codex_predecessor(
    host: &SharedHost,
    prepared: &Session,
) -> Result<Option<Handle>, ProtocolError> {
    let Ok(registry) = crate::host::agent_execution::registry(host) else {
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
        (record.handle().provider_parked()
            && chat::is_prepared_resume(&record.current_session(), prepared))
        .then(|| record.handle())
    }))
}

pub(super) fn require_same_account_for_direct_resume(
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

pub(super) fn direct_resume_account(
    handle: &Handle,
) -> Result<&crate::account::scope::LaunchAccountScope, ProtocolError> {
    handle.launch_account_scope().map_err(|_| {
        unavailable("The original account home could not be verified. Reopen the saved conversation from Resume.")
    })
}

pub(super) fn require_same_resume_account(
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
    pub(in crate::host) static BEFORE_RETAINED_UPGRADE_CONFIRMATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}
