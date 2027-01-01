use super::*;

#[derive(Clone, Copy)]
pub(super) struct UpgradeRestart<'a> {
    pub(super) launch: &'a chat::Launch,
    pub(super) queue_budget: &'a UpgradeRestoreQueueBudget,
}

/// The reader's window can't offer the choice, so this says how to get it.
pub(super) const PROJECT_NOT_CHOSEN: &str = "This chat needs a project before it can start, and this window is too old to offer one. Reopen cagents, then choose its project. Nothing was started.";

pub(in crate::host) struct LaunchFence<'a> {
    pub(in crate::host) agent: crate::model::AgentId,
    pub(in crate::host) run: crate::model::RunId,
    pub(in crate::host) claim: &'a mut super::super::model::PreLaunchClaim,
}

pub(in crate::host) enum StartExecutionError {
    Superseded,
    Failed(ProtocolError),
}

pub(super) fn start_with_execution(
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
    start_with_execution_fenced(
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
    )
    .map_err(|error| match error {
        StartExecutionError::Failed(error) => error,
        StartExecutionError::Superseded => {
            unreachable!("unfenced start cannot report a superseded claim")
        }
    })
}

pub(super) fn start_with_execution_fenced(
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
    launch_fence: Option<LaunchFence<'_>>,
) -> Result<ServerResponse, StartExecutionError> {
    let id = session.id;
    let start = start_publishing_fenced(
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
        None,
        launch_fence,
    )?;
    // Keep the startup reservation while clearing its receipt. A provider can
    // exit immediately after attachment, and the pane may then be replaced.
    let (response, _published) = start
        .into_response(host)
        .map_err(StartExecutionError::Failed)?;
    finish_start(host, id, &response);
    Ok(response)
}

pub(super) fn finish_start(host: &SharedHost, id: TerminalId, response: &ServerResponse) {
    // An update that stopped this conversation's failed restart reported it
    // as needing a reopen. Starting it again is that reopen.
    if matches!(response, ServerResponse::ChatAttached { session, .. } if session.id == id) {
        pane_start::finish_prepared_resume(host, id);
        super::super::state::retire_stopped_upgrade_chat(host, id);
    }
}

// The normal response is already assembled for IPC. Keep it inline.
#[allow(clippy::large_enum_variant)]
pub(super) enum StartPublication {
    Attached(ServerResponse, Option<PublishedStart>),
    Confirming(Box<RetainedStart>),
}

impl StartPublication {
    pub(super) fn into_response(
        self,
        host: &SharedHost,
    ) -> Result<(ServerResponse, Option<PublishedStart>), ProtocolError> {
        match self {
            Self::Attached(response, published) => Ok((response, published)),
            Self::Confirming(mut pending) => pending.wait(host).map(|response| (response, None)),
        }
    }
}

pub(super) fn start_for_account_recovery(
    host: &SharedHost,
    client: ClientId,
    session: Session,
    execution_environment: crate::terminal_ipc::ChatExecutionEnvironment,
) -> Result<ServerResponse, ProtocolError> {
    let id = session.id;
    let mut superseded = false;
    let start = start_publishing_inner(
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
        None,
        None,
        None,
        true,
        &mut superseded,
    )?;
    let (response, _published) = start.into_response(host)?;
    finish_start(host, id, &response);
    Ok(response)
}

pub(super) fn start_publishing(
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
    reconnect: Option<&codex_reconnect::Reconnect>,
    direct_resume: Option<(&CloseTarget, &DirectResume, Option<&Origin>)>,
    replacing_completed: Option<&CloseTarget>,
) -> Result<StartPublication, ProtocolError> {
    let mut superseded = false;
    start_publishing_inner(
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
        reconnect,
        direct_resume,
        replacing_completed,
        None,
        false,
        &mut superseded,
    )
}

pub(super) fn start_publishing_fenced(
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
    reconnect: Option<&codex_reconnect::Reconnect>,
    direct_resume: Option<(&CloseTarget, &DirectResume, Option<&Origin>)>,
    replacing_completed: Option<&CloseTarget>,
    launch_fence: Option<LaunchFence<'_>>,
) -> Result<StartPublication, StartExecutionError> {
    let mut superseded = false;
    let result = start_publishing_inner(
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
        reconnect,
        direct_resume,
        replacing_completed,
        launch_fence,
        false,
        &mut superseded,
    );
    if superseded {
        return Err(StartExecutionError::Superseded);
    }
    result.map_err(StartExecutionError::Failed)
}

fn start_publishing_inner(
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
    replacing_completed: Option<&CloseTarget>,
    launch_fence: Option<LaunchFence<'_>>,
    bypass_terminal_origin: bool,
    superseded: &mut bool,
) -> Result<StartPublication, ProtocolError> {
    // Only a window from before this marker sends such a draft: it shows the
    // placeholder folder as if it were the chat's project.
    if session.awaits_project() {
        return Err(error(PROJECT_NOT_CHOSEN));
    }
    let restart_launch = upgrade_restart.map(|restart| restart.launch);
    let restores_stopped = direct_resume.is_some_and(|(_, resume, _)| resume.restores_stopped());
    let codex_direct = restores_stopped && session.launch.provider == Provider::Codex;
    let crashed_resume = direct_resume.filter(|(_, resume, _)| resume.crashed());
    let replacing_failed =
        direct_resume.and_then(|(owner, resume, _)| resume.replaces_failed().then_some(owner));
    let replacing_completed = replacing_failed.or(replacing_completed);
    if let Some((original, _, _)) = direct_resume {
        original.require_current(host)?;
        direct_resume_account(&original.handle)?;
    }
    let antigravity_policy = if restores_stopped && session.launch.provider == Provider::Antigravity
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
    if (restores_stopped || reconnect.is_some_and(|reopen| reopen.stopped.is_some()))
        && super::super::agent_execution::mailbox::defers_for_update(host)
    {
        return Err(retryable_unavailable(
            super::super::agent_execution::NEW_WORK_HELD,
        ));
    }
    let login_registry = direct_resume
        .filter(|(_, resume, _)| resume.signs_in() && resume.source.launch.session_id.is_none())
        .map(|_| super::super::agent_execution::registry(host).map_err(retryable_unavailable))
        .transpose()?;
    // One whose helper was killed leaves a record that reads as an owner.
    retained_actor::release_ended_startups(host, &session, false).map_err(retryable_unavailable)?;
    if !session.native_continuity.retains_provider() {
        retained_actor::forget_lost_startups(host, &session);
    }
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
    // A named Start in place of a retained owner an earlier boot left runs
    // under the account home that owner used.
    if chat::runtime::supports_retained_json_lines(session.launch.provider)
        && session.launch.session_id.is_some()
        && !session.native_continuity.retains_provider()
        && super::super::agent_execution::registry(host).is_ok()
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
        replacing_completed,
        reconnect.is_some(),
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
    super::super::account_lifecycle::ensure_antigravity_launch(host, &session.launch.recipe)?;
    super::super::account_lifecycle::ensure_launch(
        host,
        &session.launch.recipe.working_directory,
        &session.launch.recipe.environment,
        &crate::account::launch_credential_overrides(&session.launch.recipe),
        true,
    )?;
    // Main has no immutable captured-home authority for legacy/native
    // reattachment. Refuse that path during mutation rather than infer it.
    let already_hosted = host.chat_presentation().contains(session.id);
    if already_hosted
        || source.is_some()
        || session.terminal.is_some()
        || !matches!(
            session.native_continuity,
            chat::NativeContinuity::ReconnectOnly
        )
    {
        super::super::account_lifecycle::ensure_idle(host)?;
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
            record.handle().owns_work()
                && session.launch.provider == Provider::Codex
                && record.session().launch.provider == Provider::Codex
                && record.handle().session_id() == session.launch.session_id
                && record.session().terminal.as_ref().is_some_and(|terminal| {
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
            let attachment = {
                let mut stream = record.stream();
                stream.subscribers.entry(client).or_insert(false);
                if !stream.observations.contains_key(&client) {
                    let after_generation = stream.handle.observe_next_update();
                    stream.observations.insert(
                        client,
                        Observation {
                            after_generation,
                            ..Observation::default()
                        },
                    );
                }
                (
                    stream.session.clone(),
                    stream.handle.clone(),
                    stream.execution_instance,
                )
            };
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
    let mut source_recipe = None;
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
                selection_authorized |= record.handle().owns_work()
                    && record.session().launch == session.launch
                    && record
                        .session()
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
        if let Some(restart) = restart_launch {
            if fresh.is_some()
                || restart.provider != session.launch.provider
                || restart.session_id.as_deref() != Some(id.as_str())
                || (restart.terminal_recipe().as_ref() != Some(&recipe)
                    // Its terminal leaves the thread its own permissions.
                    && !(restart.provider == Provider::Codex
                        && restart.resumes_in_terminal(&recipe)))
            {
                return Err(error(
                    "Restored source differs from its exact confirmed restart recipe",
                ));
            }
        } else {
            session.launch.recipe = recipe.clone();
            session.launch.session_id = fresh.is_none().then_some(id);
            // What somebody chose in the terminal since it started counts here
            // too.
            if let Some(mode) = super::super::agent_execution::continuation::narrowed_in_terminal(
                &process,
                &session.launch,
            ) && !chat::apply_claude_permission_mode(&mut session.launch.recipe, &mode)
            {
                return Err(unavailable(
                    "The terminal's permission mode can't be kept in chat.",
                ));
            }
        }
        source_process = Some(process);
        source_recipe = Some(recipe);
        source_fresh = fresh;
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        validate_proof(Some(proof), state.proof())?;
        let record = state
            .terminals
            .get_mut(&session.id)
            .ok_or_else(|| error("The proven source terminal no longer exists"))?;
        if record.set_resume_hint(hint.as_deref()) {
            let handle = record.handle.clone();
            state
                .presentation
                .set_resume_hint(session.id, &handle, hint.clone());
            if let Some(updates) = host.services().terminal_metadata() {
                updates.offer(session.id);
            }
            state.inventory_generation += 1;
        }
    }
    // A Codex TUI remains live while its native view is detached. Switching
    // that proven source back is an attachment, never a second daemon writer.
    if source.is_some() && !terminate_source && session.launch.provider == Provider::Codex {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down() {
            return Err(retryable_unavailable("Daemon is shutting down"));
        }
        validate_proof(source.as_ref(), state.proof())?;
        if let Some(record) = state.chats.get_mut(&session.id)
            && record.handle().owns_work()
        {
            if record.session().launch.provider != session.launch.provider
                || record.session().launch.recipe != session.launch.recipe
                || record.handle().session_id() != session.launch.session_id
                || record
                    .session()
                    .terminal
                    .as_ref()
                    .map(|terminal| terminal.id)
                    != Some(session.id)
            {
                return Err(error(
                    "Retained chat does not match this exact Codex source",
                ));
            }
            record.stream().subscribe(client);
            let attachment = (
                record.session(),
                record.handle(),
                record.execution_instance(),
            );
            drop(state);
            terminal_origin::attached(
                host,
                &session.launch,
                &attachment.1.execution_environment().0,
            )?;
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
    let allocator = host.proof().clone();
    let listeners = host.codex_listeners();
    let held_from_lost_daemon =
        if source.is_none() && direct_resume.is_none() && restart_launch.is_none() {
            native_recovery::lost_daemon_chat(host, &requested_source, &allocator)
        } else {
            None
        };
    // What a window may still ask for it by. After a restart of the computer,
    // chats come back as that finds them.
    let held_since_boot = held_from_lost_daemon.as_ref().filter(|held| {
        held.proof
            .as_ref()
            .is_some_and(|proof| proof.boot_id == allocator.boot_id)
    });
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
    super::super::account_lifecycle::ensure_launch(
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
    let restore_actor = direct_resume
        .is_some_and(|(_, resume, _)| resume.permission_mode.is_some() || restores_stopped);
    let terminal_origin = if !saved_history_only
        && !bypass_terminal_origin
        && source.is_none()
        && !restore_actor
        && parked_codex.is_none()
    {
        terminal_origin::for_resume(host, recorded_process_launch, &execution_environment.0)?
    } else {
        None
    };
    let mut resume_launch = None;
    let mut resume_environment = None;
    if let Some((original, resume, _)) = direct_resume
        && (restore_actor || terminal_origin.is_some())
    {
        let mut launch = recorded_process_launch.clone();
        if let Some(mode) = &resume.permission_mode
            && !chat::apply_native_permission_mode(&mut launch.recipe, launch.provider, mode)
        {
            return Err(unavailable(
                "The stopped conversation's permission mode cannot be restored.",
            ));
        }
        // A Codex thread is asked for its own as it is taken up again.
        if let Some(settings) = resume.settings()
            && launch.provider != Provider::Codex
        {
            let provider = launch.provider;
            super::super::agent_execution::settings::apply_recorded_model_settings(
                &mut launch.recipe,
                provider,
                settings.model.as_deref(),
                settings.reasoning.as_deref(),
            );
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
    let terminal_exact_environment = terminal_origin
        .as_ref()
        .and_then(|origin| origin.exact.as_ref());
    let terminal_from_daemon = terminal_origin.is_some() && terminal_exact_environment.is_none();
    let effective_launch = resume_launch
        .as_ref()
        .or_else(|| terminal_origin.as_ref().map(|origin| &origin.launch))
        .unwrap_or(recorded_process_launch);
    let effective_source = if saved_history_only {
        None
    } else {
        resume_environment
            .as_ref()
            .or(source_execution.as_ref())
            .or(terminal_exact_environment)
    };
    let mut process_launch = prepare_native_process_launch(
        effective_launch,
        (!saved_history_only && source.is_none() && effective_source.is_none()).then(|| {
            let mut daemon = crate::model::agent_recovery::fresh_native_environment(
                session.launch.provider,
                false,
            );
            if let Some(origin) = &terminal_origin {
                origin.filter(&mut daemon);
            }
            daemon
        }),
        // A parked Codex chat or a conversation coming from a terminal was
        // eligible only under its own / daemon settings. The window can belong
        // to a different account.
        if saved_history_only
            || parked_codex.is_some()
            || terminal_from_daemon
            || terminal_exact_environment.is_some()
        {
            &empty_execution_environment
        } else {
            &execution_environment.0
        },
        effective_source,
    )?;
    if let Some(origin) = &terminal_origin {
        origin.check(host, &mut process_launch)?;
    }
    if !saved_history_only && source.is_none() && terminal_exact_environment.is_none() {
        take_current_session(
            &mut process_launch.recipe,
            &effective_launch.recipe,
            if terminal_from_daemon {
                &empty_execution_environment
            } else {
                &execution_environment.0
            },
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
        && reconnect.map_or(
            execution.is_none(),
            codex_reconnect::Reconnect::refreshes_path,
        )
        && resume_environment.is_none()
        && terminal_exact_environment.is_none()
        && !saved_history_only
        && !process_launch.recipe.unset_environment.contains("PATH")
    {
        // The same refresh Accounts uses, on the connection's worker and
        // before constructors or preflight inspect the provider executable.
        // A checkpoint batch can share its successor's first shell read.
        // Use the request's user-scoped launcher settings here. A saved or
        // project recipe can set provider environment, but cannot select the
        // profile the daemon's discovery shell runs.
        let caller = if parked_codex.is_some() || terminal_from_daemon {
            &empty_execution_environment
        } else {
            &execution_environment.0
        };
        daemon_shell_search_path(Some(caller), restart_launch.is_none()).and_then(|shell_path| {
            let selected = effective_launch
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
    let ambient_path = if source.is_none()
        && restart_launch.is_none()
        && !saved_history_only
        && session.launch.session_id.is_none()
        && let Some(login_path) = crate::account::probe::current_search_path()
        && let Some(path) = combined_login_search_path(&process_launch.recipe, &login_path)
    {
        if process_launch.recipe.environment.get("PATH") == Some(&path) {
            None
        } else {
            Some(
                process_launch
                    .recipe
                    .environment
                    .insert("PATH".into(), path),
            )
        }
    } else {
        None
    };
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
    if (reconnect.is_some() || codex_direct) && owned_socket.is_none() {
        return Err(retryable_unavailable(
            "The agent's Codex listener is still serving or cannot be restarted",
        ));
    }
    if process_launch.provider != Provider::Codex && !saved_history_only {
        check_launch_account(&process_launch)?;
    }
    // This map is fully materialized. Match env_clear: absent selectors stay
    // absent, and constructor admission uses the same captured removals.
    super::super::account_lifecycle::ensure_launch_at_directory(
        host,
        &process_launch.recipe.working_directory,
        &process_launch.recipe.environment,
        &process_launch.recipe.unset_environment,
        false,
        execution
            .as_ref()
            .and_then(|context| context.directory.as_deref()),
    )?;
    super::super::account_lifecycle::ensure_launch(
        host,
        &process_launch.recipe.working_directory,
        &process_launch.recipe.environment,
        &process_launch.recipe.unset_environment,
        false,
    )?;
    if process_launch.provider == Provider::Codex && !saved_history_only {
        super::super::agent_execution::continuation::opens_fork(host, &requested_source);
    }
    // A person used an automation's chat, and what they set there isn't for the
    // run that it opens for.
    let as_defined = host
        .execution()
        .opens_as_defined(process_launch.session_id.as_deref());
    if source.is_none() && !saved_history_only {
        // What the last process changed to before it ended counts too, also where
        // only the conversation's own record tells.
        super::super::agent_execution::continuation::last_look(host, requested_source.id);
        if !as_defined {
            super::super::agent_execution::continuation::narrowed_elsewhere(
                host,
                &requested_source,
                &process_launch,
                kept_mode_within_limits(host, &requested_source, &process_launch),
            );
        }
    }
    let kept = if !as_defined && !saved_history_only && source.is_none() && restart_launch.is_none()
    {
        retained_resume::settings_for_successor(
            host,
            &requested_source,
            &process_launch,
            &allocator,
        )
        .map_err(setup_error)?
        .map(|settings| settings_to_open_with(host, &requested_source, &process_launch, settings))
    } else {
        None
    };
    // They come with the mode its last process had, if that changed at all.
    let mode_saved = kept.is_some();
    let follows_unnamed = !saved_history_only
        && source.is_none()
        && restart_launch.is_none()
        && process_launch.provider.speaks_acp()
        && retained_resume::follows_unnamed(host, &requested_source).map_err(setup_error)?;
    let mut keeps_model = false;
    let (claude_settings, antigravity_policy) = match kept {
        Some(retained_resume::SuccessorSettings::Claude(settings)) => {
            (Some(settings), antigravity_policy)
        }
        Some(retained_resume::SuccessorSettings::Antigravity(settings)) => {
            if !chat::apply_native_permission_mode(
                &mut process_launch.recipe,
                Provider::Antigravity,
                settings.policy.mode(),
            ) {
                return Err(unavailable(
                    "The stopped conversation's permission mode cannot be restored.",
                ));
            }
            // One that never got ready reported no model, so its launch's own
            // stays.
            if settings.model.is_some() {
                super::super::agent_execution::settings::apply_recorded_model_settings(
                    &mut process_launch.recipe,
                    Provider::Antigravity,
                    settings.model.as_deref(),
                    settings.reasoning.as_deref(),
                );
                keeps_model = true;
            }
            (None, Some(settings.policy))
        }
        // One that ran in here left its policy with its handle. What was chosen
        // since counts for it as for the others.
        None => {
            let policy = antigravity_policy.map(|policy| {
                let had = policy.mode().to_owned();
                policy.in_mode(mode_to_open_with(
                    host,
                    &requested_source,
                    &process_launch,
                    had,
                ))
            });
            if let Some(policy) = &policy
                && !chat::apply_native_permission_mode(
                    &mut process_launch.recipe,
                    Provider::Antigravity,
                    policy.mode(),
                )
            {
                return Err(unavailable(
                    "The stopped conversation's permission mode cannot be restored.",
                ));
            }
            (None, policy)
        }
    };
    // Muse's launch decides whether it has a sandbox, and it can act before it
    // is given another mode, so one that allows less starts in that.
    let mut muse_opens_in = None;
    if process_launch.provider == Provider::Muse
        && !as_defined
        && !saved_history_only
        && source.is_none()
        && restart_launch.is_none()
        && let Some(mode) = kept_mode_within_limits(host, &requested_source, &process_launch)
        && chat::acp_permission_mode(&process_launch.recipe, Provider::Muse).is_some_and(
            |launched| {
                launched != mode
                    && crate::agent_execution::permission::allows_no_more(
                        Provider::Muse,
                        &launched,
                        &mode,
                    )
            },
        )
    {
        chat::apply_native_permission_mode(&mut process_launch.recipe, Provider::Muse, &mode);
        muse_opens_in = Some(mode);
    }
    if !saved_history_only
        && source.is_none()
        && direct_resume
            .as_ref()
            .is_none_or(|(_, resume, _)| resume.settings().is_none())
        && process_launch.session_id.is_some()
        && process_launch.provider != Provider::Codex
        && let Some((model, effort)) = recorded_agent_model_settings_for_resume(
            host,
            requested_source.id,
            process_launch.provider,
        )
        // What was chosen for an agent is at least as new as what its last
        // process left. One nothing was chosen for goes on with the latter.
        && (!keeps_model || model.is_some() || effort.is_some())
    {
        super::super::agent_execution::settings::apply_recorded_model_settings(
            &mut process_launch.recipe,
            process_launch.provider,
            model.as_deref(),
            effort.as_deref(),
        );
    }
    // The issued descriptor stays as it is: this start alone names the switch.
    let assumes_sandbox = process_launch.provider == Provider::Antigravity
        && super::super::agent_execution::sandbox::keep(
            host,
            [session.id, requested_source.id],
            process_launch.session_id.as_deref(),
            &mut process_launch.recipe,
        )
        .map_err(retryable_unavailable)?;
    let (mut spec, mut adapter) = if let Some(owned_socket) = owned_socket {
        if let Some((original, resume, _)) = crashed_resume {
            // The stopped chat was admitted with a policy. Ask for it by name:
            // Codex alone restores only some of what changed in the chat.
            let policy = original.handle.stopped_codex_policy().ok_or_else(|| {
                retryable_unavailable(
                    "The stopped Codex conversation's permissions could not be verified. The draft is kept.",
                )
            })?;
            let settings = resume.settings().cloned();
            let (model, reasoning) =
                settings.map_or((None, None), |settings| (settings.model, settings.reasoning));
            chat::protocol::codex::create_with_listener_after_crash(
                &process_launch,
                owned_socket,
                policy,
                model,
                reasoning,
                original
                    .handle
                    .stopped_queue()
                    .into_iter()
                    .map(|message| message.id)
                    .collect(),
            )
        } else {
            chat::protocol::codex::create_with_listener_for_start(&process_launch, owned_socket)
        }
    } else if source.is_some() {
        chat::protocol::create_for_terminal_handoff(&process_launch)
    } else if let Some(policy) = &antigravity_policy {
        chat::protocol::create_for_antigravity_policy_resume(&process_launch, policy)
    } else if process_launch.provider == Provider::Claude
        && !process_launch.needs_read_only_history()
        && restart_launch.is_none()
        && lost_with_power(host, requested_source.id)
        && chat::protocol::claude::history_is_gone(&process_launch)
    {
        tracing::warn!(chat = %requested_source.id, "a conversation was lost with the power; it begins anew");
        chat::protocol::create_claude_anew(&process_launch, claude_settings)
    } else if process_launch.provider == Provider::Claude
        && !process_launch.needs_read_only_history()
        && retained_actor::enabled(Provider::Claude, &chat::protocol::TransportSpec::JsonLines)
    {
        // The helper reads the history it will show and page through.
        chat::protocol::create_unread_claude(&process_launch, claude_settings)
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
    let mut opening = trust::apply(
        host,
        &session,
        execution.is_some(),
        &mut spec,
        adapter.as_mut(),
    )
    .map_err(error)?;
    if process_launch.provider == Provider::Codex && source.is_none() && !saved_history_only {
        if let Some(mode) = chosen_mode_within_limits(host, &requested_source, &process_launch) {
            adapter.await_permission_mode(&mode);
            if super::super::agent_execution::continuation::is_recorded(host, &requested_source) {
                adapter.awaited_mode_is_recorded();
            }
            if super::super::agent_execution::continuation::is_most(host, &requested_source) {
                adapter.awaited_mode_is_most();
            }
        }
        if let Some(mode) = mode_started_by_agent(host, &requested_source) {
            adapter.started_by_agent(mode.as_deref());
        }
        if let Some(mode) = super::super::agent_execution::continuation::mode_left(host, &session) {
            adapter.left_permission_mode(&mode);
        }
    }
    if process_launch.provider == Provider::Codex
        && !saved_history_only
        && let Some(left) =
            super::super::agent_execution::continuation::left_to_do(host, &requested_source)
    {
        adapter.take_over(&left);
    }
    let begins_codex_thread = process_launch.provider == Provider::Codex
        && process_launch.session_id.is_none()
        && source.is_none()
        && !saved_history_only;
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
        && let Ok(registry) = super::super::agent_execution::registry(host)
    {
        super::super::agent_execution::working_directory::for_conversation(&registry, &session)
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
        (None, None) if remote || replacing_failed.is_some() => Some(Arc::new(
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
        super::super::agent_execution::holds::admit(
            host,
            [session.id, requested_source.id],
            process_launch.session_id.as_deref(),
        )?;
        check_launch_account(&session.launch)?;
    }
    // Provider-specific process fields derive from the prepared launch.
    // No environment overlay may follow constructor history/title reads.
    spec.withhold_environment();
    spec.messages = crate::host::agent_execution::mailbox::recognizer(host, session.id);
    super::super::account_lifecycle::ensure_launch_at_directory(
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
    opening.extend(assumes_sandbox.then(super::super::agent_execution::sandbox::notice));
    initial
        .events
        .extend(opening.iter().cloned().map(chat::Event::Item));
    let store = chat::runtime::preflight_for_start(&spec, &mut initial).map_err(setup_error)?;
    if terminate_source && source.is_none() {
        return Err(error("Source termination requires an exact host proof"));
    }
    let (source_handle, replacing) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        require_unreserved_terminals(&state, &session)?;
        if state.shutting_down() {
            return Err(retryable_unavailable("Daemon is shutting down"));
        }
        if let Some(receipt) = state.chat_handoffs.get(&session.id) {
            receipt.validate_source(&session)?;
            return Err(retryable_unavailable(
                "This chat already returned to terminal; reattach and complete that handoff instead of starting another writer",
            ));
        }
        let mut replacing = None;
        state.settle_returning_chats();
        let recovering = if let Some(record) = state.chats.get(&session.id) {
            if record.returning_terminal() {
                if record.session().launch.provider != session.launch.provider
                    || record.session().launch.recipe != session.launch.recipe
                    || record.handle().session_id() != session.launch.session_id
                {
                    return Err(error(
                        "Explicit recovery must retain the exact closed chat identity",
                    ));
                }
                return Err(retryable_unavailable(
                    "Retry the pending terminal handoff or explicitly close it before starting another native writer",
                ));
            }
            if record.handle().owns_work()
                && !replacing_completed.is_some_and(|owner| owner.replaces_completed(record))
            {
                if record.session().launch.provider != session.launch.provider
                    || record.session().launch.recipe != session.launch.recipe
                    || record.handle().session_id() != session.launch.session_id
                {
                    return Err(error(
                        "Explicit recovery must retain the exact closed chat identity",
                    ));
                }
                return Err(retryable_unavailable(
                    "Chat already owns work; attach instead of starting another writer",
                ));
            }
            // A reconnect names the earlier daemon's process, which it has
            // proved ended, and only a saved transcript can stand here then.
            if reconnect.is_none() || !record.handle().is_read_only_history() {
                validate_proof(session.proof.as_ref(), state.proof())?;
            }
            if record.session().launch.provider != session.launch.provider
                || record.session().launch.recipe != session.launch.recipe
                || record.handle().session_id() != session.launch.session_id
            {
                return Err(error(
                    "Explicit recovery must retain the exact closed chat identity",
                ));
            }
            if record.handle().is_completed()
                && record.handle().actor_identity().is_none()
                && !record.handle().is_read_only_history()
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
            let mut launch = record.session().launch.clone();
            launch.session_id = record.handle().session_id();
            if same_conversation(&launch, &session.launch)
                && record.handle().owns_work()
                && !replacing_completed.is_some_and(|owner| owner.replaces_completed(record))
            {
                return Err(retryable_unavailable(
                    "This exact conversation already has a daemon writer or unconfirmed backend work; attach to its existing chat",
                ));
            }
        }
        if capacity::starting_elsewhere(&state, &session)
            || retained_actor::local_startup_conflicts(&state, &session, retrying)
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
    let mut remote_startup = None;
    let mut closed_remote_before_install = false;
    let result = (|| {
        if let Some((original, _, _)) = direct_resume {
            original.require_current(host)?;
            require_same_account_for_direct_resume(original, &spec, session.launch.provider)?;
        }
        // Also for a window, which may end before it has saved its draft.
        if let Some((original, _, _)) = crashed_resume
            && session.launch.provider == Provider::Codex
        {
            archive_crashed_queue(host, original, session.clone())?;
        }
        if let Some((previous, current)) = &replacing {
            previous.require_current(host)?;
            super::super::agent_execution::flush_observations(
                host,
                previous.source.id,
                previous.instance,
            )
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
                || source_recipe.as_ref() != Some(&current_recipe)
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
                    if let Ok(registry) = super::super::agent_execution::registry(host) {
                        let managed = registry
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .agent_for_session(terminal.id())
                            .map_err(retryable_unavailable)?
                            .and_then(|agent| agent.session)
                            .is_some_and(|current| current.same_process(&terminal));
                        if managed {
                            if !super::super::model::Registry::terminal_resumes_chat(
                                source, &session,
                            ) {
                                return Err(unavailable(
                                    "The managed terminal does not name this chat's exact resume ID",
                                ));
                            }
                            managed_handoff = Some((registry, terminal));
                        }
                    }
                    terminal_origin::remember(
                        host,
                        &session.launch,
                        &process_launch.recipe.environment,
                    )?;
                    stop_source(&handle, &mut frozen)?;
                    if let Some((registry, terminal)) = &managed_handoff {
                        registry
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .stop_agent_process(terminal, super::super::agent_execution::now())
                            .map_err(retryable_unavailable)?;
                    }
                }
            } else if source_fresh.is_none() {
                let shared = current_execution.unwrap_or_else(|| {
                    crate::model::agent_recovery::settings_shared_with(&current_process)
                });
                terminal_origin::attached(host, &session.launch, &shared)?;
            }
        }
        if source_fresh.is_some() && pending_fresh.is_none() {
            return Err(unavailable(
                "The fresh source exited before it could be frozen; no replacement was started",
            ));
        }
        {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state.shutting_down() {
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
        let recovery_environment = {
            let mut environment = spec.environment.clone();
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
            if let Some(parked) = reconnect.parked() {
                parked
                    .validate_launch(&spec, &recovery_environment)
                    .map_err(retryable_unavailable)?;
            }
            // The owned-listener admission above proved the old execution
            // ended while this start held its reservation. Never replay its work.
            reconnect.stop_previous()?;
        }
        if source.is_none() && !saved_history_only {
            super::super::agent_execution::continuation::recall_mode(
                host,
                &requested_source,
                &process_launch,
                mode_saved || agent_mode_for_resume(host, &requested_source).is_some(),
            );
        }
        let delegated_source = session.clone();
        let mut authority_registered = false;
        // Capability is transient process context, never a public launch
        // recipe. A fresh provider may delegate only as its real session.
        if !matches!(
            spec.transport,
            chat::protocol::TransportSpec::History
                | chat::protocol::TransportSpec::UnixWebSocket { .. }
        ) && let Ok(registry) = super::super::agent_execution::registry(host)
        {
            let authority = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .fresh_agent_authority(&crate::agent_execution::HostedSession::Chat(
                    session.clone(),
                ))
                .map_err(retryable_unavailable)?;
            authority_registered = true;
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
        let prepared = remote
            .then(|| chat::protocol::Prepared::of(&process_launch, adapter.as_ref()))
            .transpose()
            .map_err(unavailable)?;
        if remote {
            let context = execution
                .clone()
                .ok_or_else(|| unavailable("Retained startup lost its pinned execution context"))?;
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state.shutting_down() {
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
                    context: context.clone(),
                    local: false,
                    owned_codex: None,
                    failed_close: None,
                },
            );
            remote_startup = Some((startup_source.clone(), context));
        } else if let Some(context) = execution
            .as_ref()
            .filter(|_| agent_directory.is_some() || replacing_failed.is_some())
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
        if crashed_resume.is_some() {
            crashed::starting(
                &mut host.lock().unwrap_or_else(|p| p.into_inner()),
                &requested_source,
            );
        }
        if let Some(fence) = launch_fence {
            let registry =
                super::super::agent_execution::registry(host).map_err(retryable_unavailable)?;
            let marked = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .mark_agent_launch_spawning(fence.agent, fence.run, fence.claim)
                .map_err(retryable_unavailable)?;
            if marked == super::super::model::ClaimCas::Superseded {
                managed_startup = None;
                remote_startup = None;
                if remote && let Some(context) = execution.as_ref() {
                    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                    if state
                        .native_actor_startups
                        .get(&id)
                        .is_some_and(|pending| pending.matches_owner(&startup_source, context))
                    {
                        state.native_actor_startups.remove(&id);
                    }
                }
                if authority_registered {
                    let _ = registry
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .retire_agent_authority(&crate::agent_execution::HostedSession::Chat(
                            delegated_source.clone(),
                        ));
                }
                *superseded = true;
                return Err(retryable_unavailable(
                    "Agent launch claim was superseded before spawning",
                ));
            }
        }
        let handle = if let Some(prepared) = prepared {
            // The helper creates and owns the sole live reducer and Store, so
            // it is told of the rows that only `initial` here has.
            drop((adapter, initial, store));
            Handle::start_remote_owned(
                spec,
                session.clone(),
                prepared,
                recovery_environment,
                opening,
                notify,
            )
        } else {
            let handle = Handle::start_owned(
                &host.services().chat_workers(),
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
            let patience = reconnect.patience;
            #[cfg(test)]
            let patience = codex_reconnect::confirming(patience);
            let confirmed = confirm_saved_conversation(
                &handle,
                reconnect.thread(),
                true,
                Instant::now() + patience,
                || {
                    crate::daemon::termination_requested()
                        || host
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .shutting_down()
                },
            );
            let confirmed = confirmed.and_then(|()| {
                reconnect
                    .parked()
                    .map_or(Ok(()), |parked| parked.validate_successor(&handle))
            });
            if let Err(failure) = confirmed {
                handle.close().map_err(|cleanup| {
                    retryable_unavailable(format!("{failure}. Provider cleanup failed: {cleanup}"))
                })?;
                return Err(retryable_unavailable(failure));
            }
        }
        if managed_handoff.is_some()
            && let Err(failure) = confirm_saved_conversation(
                &handle,
                session.launch.session_id.as_deref().expect("named source"),
                true,
                Instant::now() + OPENING_SAVED,
                || {
                    crate::daemon::termination_requested()
                        || host
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .shutting_down()
                },
            )
        {
            let _ = handle.close();
            closed_remote_before_install = true;
            return Err(retryable_unavailable(failure));
        }
        // The agent and its pane keep what they held from the lost daemon until
        // the conversation is open in its helper. If it can't be opened, they
        // still show a chat that can be reopened, and its helper ends: it would
        // pass for the conversation's owner, and keep the next start out.
        if remote
            && held_since_boot.is_some()
            && let Err(failure) = confirm_reopened_conversation(host, &handle, &session)
        {
            let _ = handle.close();
            if let Some(context) = &execution {
                retained_actor::end_uninstalled_startup(host, &startup_source, context);
            }
            return Err(failure);
        }
        if let Some((source, mut frozen)) = pending_fresh {
            let committed = confirm_fresh_session(
                &handle,
                &mut session.launch,
                Instant::now() + Duration::from_secs(10),
                || {
                    crate::daemon::termination_requested()
                        || host
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .shutting_down()
                },
            )
            .and_then(|()| {
                if host
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .shutting_down()
                {
                    return Err(retryable_unavailable(
                        "Daemon shutdown cancelled fresh chat handoff",
                    ));
                }
                terminal_origin::remember(
                    host,
                    &session.launch,
                    &process_launch.recipe.environment,
                )?;
                stop_source(&source, &mut frozen)
            });
            if let Err(failure) = committed {
                let _ = handle.close();
                closed_remote_before_install = true;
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
                        // A crashed one's own connection asks for what it had,
                        // and starts nothing before it has that.
                        if codex_direct && crashed_resume.is_none() {
                            require_codex_idle_policy(&original.handle, &handle)?;
                        }
                        // Antigravity and Muse opened in a mode picked since it
                        // stopped, where there is one.
                        let opened_in = antigravity_policy
                            .as_ref()
                            .map(|policy| policy.mode())
                            .or(muse_opens_in.as_deref())
                            .or(resume.permission_mode.as_deref());
                        if resume.restores_stopped()
                            && let Some(mode) = opened_in
                            && handle.permission_mode().as_deref() != Some(mode)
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
            } else if held_from_lost_daemon.is_some() {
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
            // This start has reserved the chat's ID until it is published, so
            // no other can take the run up meanwhile. One that did would have
            // left a live session, which is neither the reader nor the ended
            // one, so adoption refuses.
            if source.is_none()
                && let Ok(registry) = super::super::agent_execution::registry(host)
                && let Some(finished) = registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .finished_run_source(&requested_source)
                    .map_err(retryable_unavailable)?
            {
                aliases.push(crate::agent_execution::HostedSession::Chat(finished));
            }
            // An earlier daemon ran the provider itself, with no helper to take
            // up again, so what its agent holds ended with it. A daemon that runs
            // the provider itself settles that once the chat is published
            // (`follow_restart`); a helper takes the agent over as it is.
            if let Some(held) = &held_from_lost_daemon {
                let ended = crate::agent_execution::HostedSession::Chat(held.clone());
                super::super::agent_execution::registry(host)
                    .map_err(retryable_unavailable)?
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .stop_agent_process(&ended, super::super::agent_execution::now())
                    .map_err(retryable_unavailable)?;
                aliases.extend(
                    native_recovery::lost_daemon_sources(held, &requested_source)
                        .into_iter()
                        .map(crate::agent_execution::HostedSession::Chat),
                );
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
        if let Some(previous) = host.chat_presentation().handle(id) {
            handle.continue_from(previous.seen_generation());
        }
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down() || require_unreserved_terminals(&state, &session).is_err() {
            let retain = state.shutting_down() && remote && !state.has_committed_upgrade();
            drop(state);
            if remote {
                if !retain && let Some(context) = execution.as_ref() {
                    retained_actor::retire_refused_installed_start(
                        host,
                        &handle,
                        &startup_source,
                        &session,
                        context,
                    );
                }
            } else {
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
        let stream = super::presentation::ChatStream::shared(
            handle.clone(),
            execution_instance,
            &session,
            BTreeMap::from([(client, false)]),
            BTreeMap::from([(client, observation)]),
        );
        let record = Record {
            console_recipe: None,
            paired_terminal,
            source_process,
            stream,
            completion_observed: false,
        };
        record.set_start_mode(StartMode::Unseen);
        record.set_starts_unnoted(begins_codex_thread);
        let Some(reservation) = state.chat_spawning.get(&reservation_id).cloned() else {
            let retain = state.shutting_down() && remote && !state.has_committed_upgrade();
            drop(state);
            if remote {
                if !retain && let Some(context) = execution.as_ref() {
                    retained_actor::retire_refused_installed_start(
                        host,
                        &handle,
                        &startup_source,
                        &session,
                        context,
                    );
                }
            } else {
                let _ = handle.close();
            }
            return Err(unavailable("Native startup lost its exact reservation"));
        };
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
            session_snapshot(&record.session(), &record.handle())
                .map(Some)
                .map_err(retryable_unavailable)
        };
        let login_limit = direct_resume
            .filter(|(_, _, origin)| login_registry.is_some() && origin.is_some())
            .and_then(|_| {
                super::super::agent_execution::current_chat_limit(
                    host,
                    record.session().launch.provider,
                    &record.handle(),
                )
            });

        // What the conversation's last process had says nothing of this one,
        // which nothing can reach yet.
        if source.is_some() {
            super::super::agent_execution::continuation::taken_over(host, &record.session());
        } else if !saved_history_only {
            // Except what it changed to before it ended by itself.
            super::super::agent_execution::continuation::last_look(host, requested_source.id);
            super::super::agent_execution::continuation::opens(
                host,
                &record.session(),
                chosen_mode_within_limits(host, &requested_source, &record.session().launch)
                    .as_deref(),
            );
        }

        // Agent and pane must follow the new provider before it becomes
        // attachable, so the store is written under the host lock. The
        // registry lock and its write turn precede the host lock.
        let mut publication_store = reconnect
            .map(|reconnect| &reconnect.registry)
            .or_else(|| managed_handoff.as_ref().map(|(registry, _)| registry))
            .or(login_registry.as_ref())
            .map(|registry| super::super::model::Registry::lock_for_host_writes(registry));
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(refusal) = publication_refusal(
            &state,
            &record.session(),
            &proof,
            reservation_id,
            &reservation,
            replacing_completed,
        ) {
            let retain = state.shutting_down() && remote && !state.has_committed_upgrade();
            drop(state);
            drop(publication_store);
            if remote {
                if !retain && let Some(context) = execution.as_ref() {
                    retained_actor::retire_refused_installed_start(
                        host,
                        &record.handle(),
                        &startup_source,
                        &record.session(),
                        context,
                    );
                }
            } else {
                let _ = record.handle().close();
            }
            return Err(refusal);
        }
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                let retain = state.shutting_down() && remote && !state.has_committed_upgrade();
                drop(state);
                drop(publication_store);
                if remote {
                    if !retain && let Some(context) = execution.as_ref() {
                        retained_actor::retire_refused_installed_start(
                            host,
                            &record.handle(),
                            &startup_source,
                            &record.session(),
                            context,
                        );
                    }
                } else {
                    let _ = record.handle().close();
                }
                return Err(error);
            }
        };
        if let Some((previous, _)) = &replacing
            && state
                .chats
                .get(&id)
                .is_none_or(|record| !previous.matches(record))
        {
            let retain = state.shutting_down() && remote && !state.has_committed_upgrade();
            drop(state);
            drop(publication_store);
            if remote {
                if !retain && let Some(context) = execution.as_ref() {
                    retained_actor::retire_refused_installed_start(
                        host,
                        &record.handle(),
                        &startup_source,
                        &record.session(),
                        context,
                    );
                }
            } else {
                let _ = record.handle().close();
            }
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
                record.handle().close().map_err(|cleanup| {
                    retryable_unavailable(format!("{failure}. Provider cleanup failed: {cleanup}"))
                })?;
                return Err(retryable_unavailable(failure));
            }
        }
        let installed_handle = record.handle();
        let mut learned_login_identity = false;
        let mut accepted_login_prompt = None;
        if let Some((original, requested, retry_origin)) = direct_resume {
            if requested.restores_stopped() {
                let Some(ServerResponse::ChatAttached { snapshot, .. }) = &response else {
                    unreachable!("direct login recovery requires a confirmed snapshot");
                };
                if snapshot.exited || !snapshot.ready || record.handle().is_completed() {
                    let failure = record.handle().failure().unwrap_or_else(|| {
                        "The provider stopped before the reopened conversation could attach".into()
                    });
                    drop(state);
                    drop(publication_store);
                    let _ = record.handle().close();
                    return Err(retryable_unavailable(failure));
                }
                if requested
                    .settings()
                    .is_some_and(|settings| !settings.matches(snapshot))
                {
                    drop(state);
                    drop(publication_store);
                    let _ = record.handle().close();
                    return Err(retryable_unavailable(
                        "The provider did not confirm the stopped conversation's model settings",
                    ));
                }
            }
            if !requested.restores_stopped()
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
                    let _ = record.handle().close();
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
                let _ = record.handle().close();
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
                        && let Some(accepted) =
                            super::super::agent_execution::stage_stopped_login_prompt(
                                store,
                                &requested.source,
                                session,
                                origin,
                                login_limit.as_ref(),
                                antigravity_policy
                                    .as_ref()
                                    .is_none_or(|policy| policy.allows_prompt_again()),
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
                        let _ = record.handle().close();
                        return Err(retryable_unavailable(failure));
                    }
                }
            }
            resume.execution = ResumeExecution::Reopened(execution_instance);
        } else {
            state.direct_chat_resumes.remove(&id);
            // Its first prompt was given under the tool rules it had then.
            if follows_unnamed
                && remote
                && (process_launch.provider != Provider::Antigravity
                    || antigravity_policy
                        .as_ref()
                        .is_some_and(|policy| policy.allows_prompt_again()))
            {
                state.unnamed_chat_resumes.insert(id, execution_instance);
            } else {
                state.unnamed_chat_resumes.remove(&id);
            }
        }
        if let Some(((_, terminal), store)) =
            managed_handoff.as_ref().zip(publication_store.as_mut())
            && let Err(failure) =
                store.handoff_agent_session(terminal, &HostedSession::Chat(record.session()))
        {
            let retain = state.shutting_down() && remote && !state.has_committed_upgrade();
            drop(state);
            drop(publication_store);
            if remote {
                if !retain && let Some(context) = execution.as_ref() {
                    retained_actor::retire_refused_installed_start(
                        host,
                        &record.handle(),
                        &startup_source,
                        &record.session(),
                        context,
                    );
                }
            } else {
                let _ = record.handle().close();
            }
            return Err(retryable_unavailable(failure));
        }
        // A window that showed a crashed chat must attach again. It needs
        // the old queue for its draft, and must send nothing it held.
        if crashed_resume.is_none()
            && let Some(previous) = state.chats.get(&id)
        {
            record.carry_subscribers(previous, installed_handle.observe_next_update());
        }
        let retired = state.chats.insert(id, record);
        // The agent holds it already. If the start still fails, the agent stays,
        // to be resumed.
        if remote && held_from_lost_daemon.is_some() {
            let work = state.chat_work(id, execution_instance);
            state.idle_adoptions.insert(id, work);
        }
        if remote && let Some(held) = held_since_boot {
            let sources = native_recovery::retained_upgrade_sources(
                native_recovery::lost_daemon_sources(held, &requested_source),
                &session,
            );
            state.upgrade_chats.insert(id, sources);
        }
        let mut released_held_followups = false;
        if let Some(previous) = &retired {
            host.exited_queue_archive()
                .forget_resident(previous.execution_instance());
            state.chat_presentation.announce_changed(id);
            // A phone's watch ends with the provider it was made for, and the
            // phone attaches again when told.
            state.mobile_chat_ended(id);
            if crashed_resume.is_some() {
                let previous_stream = previous.stream();
                for &client in previous_stream.subscribers.keys() {
                    released_held_followups |= state.held_followups.set_held(id, client, false);
                }
                // The map already names the new execution. Prompt readers
                // still showing the old one to read once more, so they learn
                // that their subscription ended. A hidden pane learns on show.
                state.chat_presentation.broadcast_stream(
                    &previous_stream,
                    true,
                    ServerMessage::ChatChanged { chat_id: id },
                );
            }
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
        if released_held_followups {
            super::super::agent_execution::mailbox::wake(host);
        }
        let saved = publication_store
            .map_or(Ok(()), super::super::model::HostWrites::settle)
            .inspect_err(|error| {
                tracing::error!(%id, %error, "Could not sync the published conversation");
            });
        // Reopening a previously stopped/parked conversation withdraws any
        // deliberate-close record so a later unexpected loss is still caught (#8051).
        let mut extra = Vec::new();
        if let Some((original, _, _)) = direct_resume
            && original.source.id != id
        {
            extra.push(original.source.id);
        }
        if let Some(reconnect) = reconnect
            && reconnect.previous_id() != id
        {
            extra.push(reconnect.previous_id());
        }
        super::super::state::forget_deliberate_close_for_reopened(host, id, extra);
        if !saved_history_only {
            super::super::agent_execution::continuation::give_owed_mode(host, id);
        }
        let previous_park = if codex_direct {
            direct_resume
                .filter(|_| crashed_resume.is_none())
                .map(|(original, _, _)| &original.source)
        } else {
            reconnect.and_then(codex_reconnect::Reconnect::parked_previous)
        };
        // A power loss would bring back a binding that didn't reach the disk,
        // and it needs these settings.
        if let Some(previous) = previous_park
            && let Err(error) = saved.and_then(|()| {
                crate::chat::native_holder::supersede_parked_codex_source(previous, &allocator)
            })
        {
            tracing::warn!(%id, %error, "Could not retire the previous Codex park settings");
        }
        if let Some((registry, _)) = &managed_handoff {
            super::super::agent_execution::announce(host, registry);
        }
        if let Some(reconnect) = reconnect {
            super::super::agent_execution::announce(host, &reconnect.registry);
        }
        if learned_login_identity && let Some(registry) = &login_registry {
            super::super::agent_execution::announce(host, registry);
        }
        if let Some(accepted) = accepted_login_prompt
            && !super::super::agent_execution::mailbox::defers_for_update(host)
        {
            // The transaction admitted this as the next run. Its claim still
            // serializes with the courier, which can also start it if deferred.
            if let Err(error) = super::super::agent_execution::dispatch_accepted(host, accepted) {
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
        if let Some((source, context)) = remote_startup
            && (!failure.retryable
                || closed_remote_before_install
                || context.startup_census_source().is_some())
        {
            retained_actor::cleanup_refused_start(host, &source, &context);
        }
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

/// Looks up an open managed agent's recorded `(model, reasoning_effort)` for a
/// non-parked / cross-boot resume of `session_id` (or its immediate prepared
/// predecessor), so private resume argv stays in step with `agent set` without
/// mutating the immutable issued descriptor.
fn recorded_agent_model_settings_for_resume(
    host: &SharedHost,
    session_id: TerminalId,
    provider: Provider,
) -> Option<(Option<String>, Option<String>)> {
    let registry = super::super::agent_execution::registry(host).ok()?;
    let store = registry.lock().unwrap_or_else(|p| p.into_inner());
    let agent = recorded_agent_for_resume(&store, session_id, provider)?;
    Some((agent.spec.model, agent.spec.reasoning_effort))
}

/// Whether the conversation of the agent of `session_id` may have been lost as
/// the computer went down. Where nothing is saved of any other, it was moved or
/// deleted.
fn lost_with_power(host: &SharedHost, session_id: TerminalId) -> bool {
    let Ok(registry) = super::super::agent_execution::registry(host) else {
        return false;
    };
    let store = registry.lock().unwrap_or_else(|p| p.into_inner());
    recorded_agent_for_resume(&store, session_id, Provider::Claude).is_some_and(|agent| {
        store
            .agent_conversation_at_risk(agent.id, super::super::agent_execution::now())
            .unwrap_or_else(|error| {
                tracing::warn!(%error, chat = %session_id, "cannot tell whether a conversation was lost with the power");
                false
            })
    })
}

/// The permission mode the person chose for the saved conversation of
/// `session`, whether or not an agent has it. Whatever opens that in a new
/// process asks here.
pub(in crate::host) fn chosen_mode_for_resume(
    host: &SharedHost,
    session: &Session,
) -> Option<String> {
    session.launch.session_id.as_ref()?;
    let agent_mode = agent_mode_for_resume(host, session);
    super::super::agent_execution::continuation::chosen_mode(host, session, agent_mode)
}

/// The permission mode an agent or an automation started the saved
/// conversation of `session` in, which its starter's own bounded then. The
/// inner `None` is a start that named none, the outer a conversation nobody but
/// the person started.
pub(super) fn mode_started_by_agent(
    host: &SharedHost,
    session: &Session,
) -> Option<Option<String>> {
    session.launch.session_id.as_ref()?;
    let registry = super::super::agent_execution::registry(host).ok()?;
    let store = registry.lock().unwrap_or_else(|p| p.into_inner());
    let agent = recorded_agent_for_resume(&store, session.id, session.launch.provider)?;
    matches!(
        agent.origin,
        crate::agent_execution::Origin::Child { .. }
            | crate::agent_execution::Origin::Automation { .. }
    )
    .then_some(agent.spec.permission_mode)
}

/// [`chosen_mode_for_resume`], or what a project that is off leaves of it in a
/// process that `launch` starts. The caller doesn't hold the registry.
fn chosen_mode_within_limits(
    host: &SharedHost,
    session: &Session,
    launch: &chat::Launch,
) -> Option<String> {
    chosen_mode_for_resume(host, session)
        .map(|mode| trust::mode_within_limits(host, session, launch, mode))
}

/// The permission mode kept for the saved conversation of `session`, also one
/// of its agent that allows no less than the launch, or what a project that is
/// off leaves of it in a process that `launch` starts. The caller doesn't hold
/// the registry.
fn kept_mode_within_limits(
    host: &SharedHost,
    session: &Session,
    launch: &chat::Launch,
) -> Option<String> {
    chosen_mode_for_resume(host, session)
        .or_else(|| agent_mode_for_resume(host, session))
        .map(|mode| trust::mode_within_limits(host, session, launch, mode))
}

/// `settings`, which the last process of `session` had, for the one that
/// `launch` starts. The caller holds neither the host nor the registry.
fn settings_to_open_with(
    host: &SharedHost,
    session: &Session,
    launch: &chat::Launch,
    settings: retained_resume::SuccessorSettings,
) -> retained_resume::SuccessorSettings {
    let Some(had) = settings.permission_mode().map(str::to_owned) else {
        return settings;
    };
    settings.in_permission_mode(mode_to_open_with(host, session, launch, had))
}

/// The permission mode the process that `launch` starts opens in, where the
/// last one of `session` `had` one. The caller holds neither the host nor the
/// registry.
fn mode_to_open_with(
    host: &SharedHost,
    session: &Session,
    launch: &chat::Launch,
    had: String,
) -> String {
    use super::super::agent_execution::continuation;
    // What the last process changed to before it ended counts too.
    continuation::last_look(host, session.id);
    let chosen = chosen_mode_for_resume(host, session);
    continuation::mode_to_open_in(host, session, launch, chosen, had)
}

/// The permission mode saved of the agent whose conversation `session` has.
fn agent_mode_for_resume(host: &SharedHost, session: &Session) -> Option<String> {
    let registry = super::super::agent_execution::registry(host).ok()?;
    let store = registry.lock().unwrap_or_else(|p| p.into_inner());
    let agent = recorded_agent_for_resume(&store, session.id, session.launch.provider)?;
    store.agent_chosen_mode(agent.id).ok().flatten()
}

/// The open agent of `provider` whose chat is `session_id`, or goes on in it.
pub(in crate::host) fn recorded_agent_for_resume(
    store: &super::super::model::Registry,
    session_id: TerminalId,
    provider: Provider,
) -> Option<crate::agent_execution::Agent> {
    match store.agent_for_session(session_id).ok().flatten() {
        Some(agent) if !agent.closed && agent.spec.provider == provider => Some(agent),
        _ => store
            .session_predecessors(session_id)
            .ok()
            .into_iter()
            .flatten()
            .find_map(|predecessor| {
                store
                    .agent_for_session(predecessor)
                    .ok()
                    .flatten()
                    .filter(|agent| !agent.closed && agent.spec.provider == provider)
            }),
    }
}
