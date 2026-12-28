//! Terminal spawn admission, launch validation, and worker installation for [`HostState`].

use super::*;

pub(super) enum TerminalPaneStart<'a> {
    Unbound,
    Pending(CardId, Option<&'a std::path::Path>),
    Retry(&'a CapturedTerminalSource),
}

pub(crate) fn spawn_terminal(
    shared: &SharedHost,
    client_id: ClientId,
    session: TerminalSession,
    options: TerminalSpawnOptions,
) -> Result<TerminalDescriptor, ProtocolError> {
    spawn_client_terminal(
        shared,
        client_id,
        session,
        options,
        TerminalPaneStart::Unbound,
        true,
    )
    .map(|(terminal, _)| terminal)
}

pub(in crate::host) fn spawn_terminal_retry(
    shared: &SharedHost,
    client_id: ClientId,
    session: TerminalSession,
    options: TerminalSpawnOptions,
    capture: &CapturedTerminalSource,
) -> Result<TerminalDescriptor, ProtocolError> {
    spawn_client_terminal(
        shared,
        client_id,
        session,
        options,
        TerminalPaneStart::Retry(capture),
        true,
    )
    .map(|(terminal, _)| terminal)
}

/// Reuse ordinary spawn admission and return the worker paired with the
/// descriptor during publication, even if the slot is reused afterwards.
pub(in crate::host) fn spawn_recovered_terminal(
    shared: &SharedHost,
    client: ClientId,
    request: crate::terminal_ipc::ClientRequest,
) -> Result<(TerminalDescriptor, uuid::Uuid), ProtocolError> {
    use crate::terminal_ipc::ClientRequest;
    let (terminal, handle) = match request {
        ClientRequest::Spawn { session, options } => spawn_client_terminal(
            shared,
            client,
            session,
            options,
            TerminalPaneStart::Unbound,
            false,
        )?,
        ClientRequest::SpawnTerminalRetry {
            capture,
            session,
            options,
        } => spawn_client_terminal(
            shared,
            client,
            session,
            options,
            TerminalPaneStart::Retry(&capture),
            false,
        )?,
        _ => unreachable!("recovery prepares an ordinary or shared terminal Spawn"),
    };
    Ok((terminal, handle.execution_instance()))
}

pub(super) fn spawn_client_terminal(
    shared: &SharedHost,
    client_id: ClientId,
    mut session: TerminalSession,
    options: TerminalSpawnOptions,
    pane: TerminalPaneStart<'_>,
    subscribe: bool,
) -> Result<(TerminalDescriptor, TerminalHandle), ProtocolError> {
    // Only a native actor's paired view or a trusted checkpoint can issue
    // allocation evidence. A generic client spawn is an ordinary terminal.
    session.owned_codex_listener = None;
    start_terminal_view_owned_reserved(
        shared,
        client_id,
        session,
        options,
        None,
        false,
        None,
        None,
        pane,
        None,
        None,
        None,
        super::super::agent_execution::terminals::acting_for(shared, client_id),
        subscribe,
    )
}

pub(super) fn pending_save_conflict() -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::ViewConflict,
        super::super::model::Registry::VIEW_SOURCE_CONFLICT,
        true,
    )
}

pub(super) fn read_pending_terminal(
    shared: &SharedHost,
    registry: &super::super::model::Registry,
    pane: crate::model::CardId,
    terminal_id: TerminalId,
) -> Result<super::super::workspace::PendingTerminal, ProtocolError> {
    super::super::workspace::pending_terminal(registry, pane, terminal_id).map_err(|error| {
        // An existing worker cannot borrow another pane's withdrawn intent.
        if error.code == ProtocolErrorCode::TerminalNotFound
            && shared
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .publication_pending
                .contains_key(&terminal_id)
        {
            pending_save_conflict()
        } else {
            error
        }
    })
}

/// Persist the exact resident publication intent; this never enters spawn
/// admission, even when retirement overtakes an earlier inventory read.
pub(in crate::host) fn retry_pending_terminal_save(
    shared: &SharedHost,
    pane: crate::model::CardId,
    terminal_id: TerminalId,
) -> Result<(), ProtocolError> {
    let writer = super::super::workspace::writer(shared)?;
    let registry = writer.lock().unwrap_or_else(|p| p.into_inner());
    let reservation = read_pending_terminal(shared, &registry, pane, terminal_id)?;
    let (handle, options) = {
        let state = shared.lock().unwrap_or_else(|p| p.into_inner());
        state.ensure_retention_available(&[terminal_id])?;
        let record = state.terminals.get(&terminal_id).ok_or_else(|| {
            ProtocolError::new(
                ProtocolErrorCode::TerminalNotFound,
                "This terminal is no longer hosted. Its pending save was kept.",
                false,
            )
        })?;
        match state.publication_pending.get(&terminal_id) {
            Some(pending)
                if pending.pane == Some(pane) && pending.handle.same_worker(&record.handle) => {}
            Some(_) => return Err(pending_save_conflict()),
            None if reservation.pane_is_pending() => return Err(pending_save_conflict()),
            None => return Ok(()),
        }
        (record.handle.clone(), record.options.clone())
    };
    // The publisher reacquires SQL before State and revalidates the original
    // pane under that transaction. A retry adds no subscriber or new worker.
    drop(registry);
    publish_installed_terminal(shared, None, terminal_id, &handle, &options).map(drop)
}

pub(in crate::host) fn spawn_pending_terminal(
    shared: &SharedHost,
    client_id: ClientId,
    pane: crate::model::CardId,
    terminal_id: TerminalId,
    options: TerminalSpawnOptions,
    transcript: Option<&std::path::Path>,
) -> Result<TerminalDescriptor, ProtocolError> {
    let session = {
        let writer = super::super::workspace::writer(shared)?;
        let registry = writer.lock().unwrap_or_else(|p| p.into_inner());
        read_pending_terminal(shared, &registry, pane, terminal_id)?.session
    };
    #[cfg(test)]
    super::super::workspace::pending_start_test_hook();
    start_terminal_view_owned(
        shared,
        client_id,
        session,
        options,
        None,
        false,
        None,
        None,
        Some((pane, transcript)),
        None,
    )
    .map(|(descriptor, _)| descriptor)
}

/// Returns the exact worker published with the descriptor. A subsequent lookup
/// by ID cannot establish ownership: another caller may already have replaced it.
pub(in crate::host) fn spawn_terminal_view_owned(
    shared: &SharedHost,
    client_id: ClientId,
    session: TerminalSession,
    options: TerminalSpawnOptions,
    execution_environment: Option<crate::terminal_ipc::ChatExecutionEnvironment>,
    paired: bool,
) -> Result<(TerminalDescriptor, TerminalHandle), ProtocolError> {
    start_terminal_view_owned(
        shared,
        client_id,
        session,
        options,
        execution_environment,
        paired,
        None,
        None,
        None,
        None,
    )
}

type ManagedTerminalDirectory = (
    super::super::agent_execution::SharedRegistry,
    super::super::agent_execution::working_directory::Opened,
);

pub(in crate::host) fn spawn_handoff_terminal(
    shared: &SharedHost,
    client_id: ClientId,
    session: TerminalSession,
    options: TerminalSpawnOptions,
    mut environment: crate::terminal_ipc::ChatExecutionEnvironment,
    directory: Option<ManagedTerminalDirectory>,
) -> Result<(TerminalDescriptor, TerminalHandle), ProtocolError> {
    // Keep the old provider's execution settings. The new terminal gets
    // its own capability when the daemon registers its process.
    environment.0.remove(crate::agent_execution::AUTHORITY_ENV);
    start_terminal_view_owned_reserved(
        shared,
        client_id,
        session,
        options,
        Some(environment),
        false,
        None,
        None,
        TerminalPaneStart::Unbound,
        None,
        None,
        directory,
        None,
        true,
    )
}

/// Starts a terminal's worker, spawning its process or, given `adoption`,
/// adopting the one a predecessor daemon's holder waits with there.
pub(super) fn start_terminal_view(
    shared: &SharedHost,
    client_id: ClientId,
    session: TerminalSession,
    options: TerminalSpawnOptions,
    execution_environment: Option<crate::terminal_ipc::ChatExecutionEnvironment>,
    paired: bool,
    adoption: Option<std::path::PathBuf>,
    previous: Option<crate::terminal::holder::Recovery>,
) -> Result<TerminalDescriptor, ProtocolError> {
    let execution_recipe = previous
        .as_ref()
        .and_then(|previous| previous.execution_recipe.clone());
    start_terminal_view_owned(
        shared,
        client_id,
        session,
        options,
        execution_environment,
        paired,
        adoption,
        previous,
        None,
        execution_recipe,
    )
    .map(|(descriptor, _)| descriptor)
}

/// Starts a terminal's worker, spawning its process or, given `adoption`,
/// adopting the one a predecessor daemon's holder waits with there.
pub(super) fn start_terminal_view_owned(
    shared: &SharedHost,
    client_id: ClientId,
    session: TerminalSession,
    options: TerminalSpawnOptions,
    execution_environment: Option<crate::terminal_ipc::ChatExecutionEnvironment>,
    paired: bool,
    adoption: Option<std::path::PathBuf>,
    previous: Option<crate::terminal::holder::Recovery>,
    pending_pane: Option<(crate::model::CardId, Option<&std::path::Path>)>,
    execution_recipe: Option<crate::model::LaunchRecipe>,
) -> Result<(TerminalDescriptor, TerminalHandle), ProtocolError> {
    start_terminal_view_owned_reserved(
        shared,
        client_id,
        session,
        options,
        execution_environment,
        paired,
        adoption,
        previous,
        pending_pane.map_or(TerminalPaneStart::Unbound, |(pane, transcript)| {
            TerminalPaneStart::Pending(pane, transcript)
        }),
        execution_recipe,
        None,
        None,
        None,
        true,
    )
}

pub(in crate::host) fn spawn_codex_view_reserved(
    shared: &SharedHost,
    client_id: ClientId,
    session: TerminalSession,
    options: TerminalSpawnOptions,
    execution_environment: Option<crate::terminal_ipc::ChatExecutionEnvironment>,
    transition: &super::super::chat::TerminalViewReservation<'_>,
) -> Result<(TerminalDescriptor, TerminalHandle), ProtocolError> {
    start_terminal_view_owned_reserved(
        shared,
        client_id,
        session,
        options,
        execution_environment,
        true,
        None,
        None,
        TerminalPaneStart::Unbound,
        None,
        Some(transition),
        None,
        None,
        true,
    )
}

/// Restart only a thin console whose previous exact holder has proved closed.
/// Keep the issued aliases and accepted launch in the new holder, so a crash
/// before native re-pairing or a window save remains recoverable.
pub(in crate::host) fn spawn_console_replacement(
    shared: &SharedHost,
    session: TerminalSession,
    options: TerminalSpawnOptions,
    aliases: &[TerminalSession],
    requested: &crate::chat::Session,
) -> Result<(TerminalDescriptor, TerminalHandle), ProtocolError> {
    let (source, previous_sources) = aliases.split_last().ok_or_else(|| {
        ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "Console replacement has no authenticated previous view",
            false,
        )
    })?;
    let relaunches: Vec<_> = aliases
        .iter()
        .cloned()
        .map(|source| crate::terminal_ipc::UpgradeRelaunch {
            source,
            recipe: session.launch.clone(),
        })
        .collect();
    let previous = crate::terminal::holder::Recovery {
        source: source.clone(),
        previous_sources: previous_sources.to_vec(),
        relaunches: relaunches.clone(),
        options: options.clone(),
        execution_environment: None,
        execution_recipe: None,
        archived_history: None,
        launched_ceiling: None,
    };
    let (_, handle) = start_terminal_view_owned_reserved(
        shared,
        0,
        session,
        options,
        None,
        true,
        None,
        Some(previous),
        TerminalPaneStart::Unbound,
        None,
        Some(&super::super::chat::TerminalViewReservation::retained_console(requested)),
        None,
        None,
        true,
    )?;
    let mut state = shared.lock().unwrap_or_else(|p| p.into_inner());
    state.adopt_upgrade_lineage(source, previous_sources, &relaunches)?;
    Ok((state.descriptor(0, source.id)?, handle))
}

pub(super) fn start_terminal_view_owned_reserved(
    shared: &SharedHost,
    client_id: ClientId,
    mut session: TerminalSession,
    mut options: TerminalSpawnOptions,
    mut execution_environment: Option<crate::terminal_ipc::ChatExecutionEnvironment>,
    paired: bool,
    adoption: Option<std::path::PathBuf>,
    previous: Option<crate::terminal::holder::Recovery>,
    pane: TerminalPaneStart<'_>,
    mut execution_recipe: Option<crate::model::LaunchRecipe>,
    transition: Option<&super::super::chat::TerminalViewReservation<'_>>,
    mut directory: Option<ManagedTerminalDirectory>,
    owner: Option<crate::agent_execution::Lineage>,
    subscribe: bool,
) -> Result<(TerminalDescriptor, TerminalHandle), ProtocolError> {
    let (pending_pane, transcript, retry) = match pane {
        TerminalPaneStart::Unbound => (None, None, None),
        TerminalPaneStart::Pending(pane, transcript) => (Some(pane), transcript, None),
        TerminalPaneStart::Retry(capture) => {
            let crate::model::CardKind::Terminal(source) = &capture.before.kind else {
                return Err(pending_save_conflict());
            };
            if session.id == source.id
                || session.predecessor != Some(source.id)
                || session.recovery_origin != Some(source.recovery_origin.unwrap_or(source.id))
            {
                return Err(pending_save_conflict());
            }
            (None, None, Some((capture, source)))
        }
    };
    if shared
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .paused_update_terminals
        .contains(&session.id)
    {
        return Err(ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            "This terminal is paused after an incomplete update; its original process could not be authenticated. Open a new terminal to continue without replaying its saved command.",
            false,
        ));
    }
    validate_launch(&session)?;
    validate_spawn_options(&options)?;
    if adoption.is_some() && client_id == 0 {
        // Daemon-internal adoption has no presenting UI client yet; start the
        // worker and its client-0 publication hidden so it neither allocates
        // render state nor bounces Visible -> Hidden before detach(0).
        options.initially_visible = false;
    }
    // Chat and recovery control connections only carry acknowledgement of
    // ownership. Their windows attach separately to get presentation.
    let subscriber = (subscribe && execution_environment.is_none()).then_some(client_id);
    if owner.is_none() && retry.is_none() {
        let repair = {
            let state = shared.lock().unwrap_or_else(|p| p.into_inner());
            state
                .publication_pending
                .get(&session.id)
                .filter(|p| p.source == session && p.pane == pending_pane)
                .map(|p| p.handle.clone())
        };
        if let Some(handle) = repair {
            let descriptor =
                publish_installed_terminal(shared, subscriber, session.id, &handle, &options)?
                    .resolve_transcript();
            return Ok((descriptor, handle));
        }
    }
    let recovery = {
        let state = shared.lock().unwrap_or_else(|p| p.into_inner());
        if transition.is_some_and(|transition| transition.replaces_console(session.id)) {
            super::super::recovery_admission::admit_console(&state, session.id)?;
        } else {
            super::super::recovery_admission::admit_original(&state, session.id)?;
        }
        // A terminal admitted as independent of recovery's originals starts
        // beside them, as a fresh conversation does. An original is adopted
        // beside the others too, but not once recovery failed as a whole.
        let independent = state.recovery_independence.contains(session.id);
        let failed = state.failed_recovery();
        if failed.is_none()
            && adoption.is_none()
            && !independent
            && state.startup_recovery().is_some()
        {
            // Not in the words that promise that nothing was done, as whoever
            // asked may have stopped something for this terminal.
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "Another session is still connecting. Try again in a moment.",
                true,
            ));
        }
        failed.filter(|_| !independent).map(str::to_owned)
    };
    if let Some(message) = recovery {
        return Err(ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            format!(
                "Startup recovery owns original terminals; no new starts are admitted: {message}"
            ),
            false,
        ));
    }

    if let Some(recipe) = &execution_recipe {
        if crate::upgrade::exact_conversation(recipe).is_none()
            || (adoption.is_some()
                && previous
                    .as_ref()
                    .and_then(|previous| previous.execution_recipe.as_ref())
                    != Some(recipe))
        {
            return Err(ProtocolError::new(
                ProtocolErrorCode::InvalidRequest,
                "Terminal restart execution does not match its authenticated source",
                false,
            ));
        }
        let mut effective = session.clone();
        effective.launch = recipe.clone();
        validate_launch(&effective)?;
    }
    if let Some(environment) = &mut execution_environment {
        execution_recipe
            .as_ref()
            .unwrap_or(&session.launch)
            .withhold_environment(&mut environment.0);
    }
    if adoption.is_some() {
        super::super::account_lifecycle::ensure_terminal_adoption(
            shared,
            execution_environment.as_ref().map(|value| &value.0),
            &crate::account::launch_credential_overrides(&session.launch),
        )?;
    }
    super::super::account_lifecycle::ensure_antigravity_launch(shared, &session.launch)?;
    super::super::account_lifecycle::ensure_launch(
        shared,
        &session.launch.working_directory,
        execution_environment
            .as_ref()
            .map(|value| &value.0)
            .unwrap_or(&session.launch.environment),
        &crate::account::launch_credential_overrides(&session.launch),
        execution_environment.is_none(),
    )?;
    if let Some(recipe) = &execution_recipe {
        // The pane retains its issued recipe, while the validated restart can
        // use another credential directory. Admit the command actually passed
        // to Worker as well as the immutable source retained above.
        let removals = crate::account::launch_credential_overrides(recipe);
        if adoption.is_some() {
            super::super::account_lifecycle::ensure_terminal_adoption(
                shared,
                execution_environment.as_ref().map(|value| &value.0),
                &removals,
            )?;
        }
        super::super::account_lifecycle::ensure_antigravity_launch(shared, recipe)?;
        super::super::account_lifecycle::ensure_launch(
            shared,
            &recipe.working_directory,
            execution_environment
                .as_ref()
                .map(|value| &value.0)
                .unwrap_or(&recipe.environment),
            &removals,
            execution_environment.is_none(),
        )?;
    }
    if adoption.is_none() {
        // A paired view shows a provider that already runs.
        if !paired {
            super::super::agent_execution::holds::admit_terminal(
                shared,
                &session,
                execution_recipe.as_ref().unwrap_or(&session.launch),
            )?;
        }
        // Its descriptor stays as it is: what it runs alone names the switch.
        execution_recipe = super::super::agent_execution::sandbox::terminal_recipe(
            shared,
            &session,
            execution_recipe,
        )?;
    }
    let terminal_id = session.id;
    #[cfg(target_os = "macos")]
    let parked = adoption.is_some()
        && shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .parks_update_terminal(terminal_id);
    #[cfg(not(target_os = "macos"))]
    let parked = false;
    let retained_environment = execution_environment.clone();
    // Adoption already inspected this holder's issued source. Keep that exact
    // receipt alias in the independently installed owner, including when the
    // startup commit fails; the relaunch projection has no ownership proof.
    let mut install_session = previous
        .as_ref()
        .map_or_else(|| session.clone(), |previous| previous.source.clone());
    if adoption.is_some() && session.resume_hint.is_some() {
        install_session.resume_hint = session.resume_hint.clone();
    }
    let held_ceiling = previous
        .as_ref()
        .and_then(|previous| previous.launched_ceiling.clone());
    #[cfg(target_os = "linux")]
    let may_defer_publication = client_id == 0
        && adoption.is_some()
        && previous.is_some()
        && pending_pane.is_none()
        && retry.is_none()
        && owner.is_none()
        && shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .workspace_reopening;
    // Pane reservations are read on the workspace writer, which is always
    // locked before HostState and never while holding it.
    let pending_writer = if parked {
        assert!(
            pending_pane.is_none(),
            "a carried holder has no fresh pane reservation"
        );
        None
    } else {
        match super::super::workspace::writer(shared) {
            Ok(writer) => Some(writer),
            #[cfg(target_os = "linux")]
            Err(_) if may_defer_publication => None,
            #[cfg(test)]
            Err(_) if pending_pane.is_none() && retry.is_none() => None,
            Err(error) => return Err(error),
        }
    };
    #[cfg(target_os = "linux")]
    let deferred_workspace = may_defer_publication && pending_writer.is_none();
    #[cfg(target_os = "linux")]
    let deferred_source = if deferred_workspace {
        // Take the same publication basis from the last committed model. If
        // even that read is unavailable, publication must compare the exact
        // saved descriptor before it can change an existing binding.
        super::super::model::Registry::read_reopening_workspace(|registry| {
            registry.terminal_publication_source(terminal_id)
        })
        .unwrap_or_else(|error| {
            tracing::debug!(%terminal_id, %error, "cannot read the carried terminal's workspace binding");
            None
        })
    } else {
        None
    };
    let setup = (crate::upgrade::is_worktree_setup_recipe(&session.launch) && adoption.is_none())
        .then(|| setup_start::admit(shared, &session, pending_pane));
    let first_setup = matches!(setup, Some(Ok(())));
    let mut original_reservation = None;
    let (mut holder_recovery, publication_source, pending_reservation) = {
        let mut registry = pending_writer
            .as_ref()
            .map(|writer| writer.lock().unwrap_or_else(|p| p.into_inner()));
        let reservation = registry
            .as_deref()
            .zip(pending_pane)
            .map(|(registry, pane)| read_pending_terminal(shared, registry, pane, terminal_id))
            .transpose()?;
        let publication_source = registry
            .as_deref()
            .map(|r| r.terminal_publication_source(terminal_id))
            .transpose()
            .map_err(model_unavailable)?
            .flatten();
        #[cfg(target_os = "linux")]
        let publication_source = publication_source.or(deferred_source);
        // Close and Retry serialize on this pane's canonical source. Keep
        // SQL admission until HostState exposes the replacement reservation:
        // a Close that commits first removes the source, and a Close that
        // follows this reservation has to keep the pane.
        let retry_admission = if let Some((capture, _)) = retry {
            let admission = registry
                .as_deref_mut()
                .ok_or_else(missing_registry)?
                .source_admission()
                .map_err(model_unavailable)?;
            admission
                .validate(capture)
                .map_err(|_| pending_save_conflict())?;
            Some(admission)
        } else {
            None
        };
        let mut state = shared.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(pending) = state.publication_pending.get(&terminal_id) {
            if owner.is_some() {
                return Err(super::super::agent_execution::terminals::used_terminal_id(
                    terminal_id,
                ));
            }
            if pending.source != session || pending.pane != pending_pane {
                return Err(pending_save_conflict());
            }
            let handle = pending.handle.clone();
            drop(state);
            drop(retry_admission);
            drop(registry);
            let descriptor =
                publish_installed_terminal(shared, subscriber, terminal_id, &handle, &options)?
                    .resolve_transcript();
            return Ok((descriptor, handle));
        }
        if let Some(reservation) = &reservation {
            // Completion is idempotent across clients, but an actor alone is
            // insufficient: its authoritative pane must still name it.
            if state.terminals.contains_key(&terminal_id) {
                if reservation.pane_is_pending() {
                    return Err(ProtocolError::new(
                        ProtocolErrorCode::ViewConflict,
                        super::super::model::Registry::VIEW_SOURCE_CONFLICT,
                        true,
                    ));
                }
                let descriptor = state.attach(client_id, terminal_id)?;
                let handle = state.terminals[&terminal_id].handle.clone();
                let descriptor = DescriptorProjection::new(descriptor, &handle);
                drop(state);
                drop(retry_admission);
                drop(registry);
                return Ok((descriptor.resolve_transcript(), handle));
            }
            if !reservation.accepts(&session) {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::ViewConflict,
                    super::super::model::Registry::VIEW_SOURCE_CONFLICT,
                    true,
                ));
            }
        }
        // A saved setup recipe is evidence, never automatic replay permission:
        // only its first start goes on, to be confirmed right before it runs.
        // Existing actor attachment above and authenticated holder adoption
        // below keep their original ownership paths; neither spawns a recipe.
        if let Some(Err(refused)) = setup {
            // Another window's first start may be under way: this one waits
            // to attach to it, as for any terminal.
            return Err(if state.spawning.contains(&terminal_id) {
                ProtocolError::new(
                    ProtocolErrorCode::TerminalAlreadyExists,
                    format!("terminal {terminal_id} already exists"),
                    false,
                )
            } else {
                refused
            });
        }
        if let Some((_, predecessor)) = retry
            && (state.is_live(&predecessor.id)
                || state.removal_in_transition(predecessor.id)
                || state.removal_has_terminal_successor(predecessor))
        {
            return Err(pending_save_conflict());
        }
        if let Some(transcript) = transcript
            && session.transcript_path.is_none()
            && crate::terminal::records_output(&session.launch)
        {
            // Publication and repair still compare the original reservation.
            original_reservation = Some(session.clone());
            session.transcript_path = Some(transcript.to_path_buf());
        }
        let executed = execution_recipe.as_ref().map_or_else(
            || session.clone(),
            |recipe| TerminalSession {
                launch: recipe.clone(),
                ..session.clone()
            },
        );
        state.reserve_spawn_for_view_reserved(
            terminal_id,
            paired.then_some(&session),
            transition,
            session.transcript_path.as_deref(),
            // What it runs, which an upgrade's relaunch may set apart from
            // its descriptor.
            Some(&executed),
            adoption.is_some(),
        )?;
        if crate::account::login::is_codex_browser(&session.launch) {
            let reserved = state.reserve_browser_login(terminal_id).and_then(|()| {
                // An adopted process already owns its callback listener.
                if adoption.is_some() {
                    return Ok(());
                }
                crate::account::login::check_callback_port().map_err(|message| {
                    ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, false)
                })
            });
            if let Err(error) = reserved {
                state.cancel_spawn(terminal_id);
                return Err(error);
            }
        }
        let holder = state.recover_holders.then(|| {
            let mut source = session.clone();
            source.continuity = TerminalContinuity::DetachedSameBoot {
                host_session_id: state.proof.host_session_id.clone(),
                boot_id: state.proof.boot_id.clone(),
                host_incarnation: state.proof.host_incarnation.clone(),
            };
            let (previous_sources, relaunches) = previous
                .map(|previous| {
                    let mut sources = previous.previous_sources;
                    sources.push(previous.source);
                    (sources, previous.relaunches)
                })
                .unwrap_or_default();
            crate::terminal::holder::Recovery {
                source,
                previous_sources,
                relaunches,
                options: options.clone(),
                execution_environment: retained_environment.clone(),
                execution_recipe: execution_recipe.clone(),
                archived_history: None,
                launched_ceiling: None,
            }
        });
        (holder, publication_source, reservation)
    };
    // The reservation is visible to a census on another connection before
    // the worker starts. Neither the registry nor HostState is locked here.
    #[cfg(test)]
    if let Some(hook) = AFTER_SPAWN_RESERVATION.with(|slot| slot.borrow_mut().take()) {
        hook();
    }

    // Fresh holders receive this exact daemon-issued source. Retain it after
    // successful startup instead of the caller's proofless relaunch projection.
    // Adoption keeps its independently installed previous source above.
    let registered_session = holder_recovery
        .as_ref()
        .map_or_else(|| session.clone(), |recovery| recovery.source.clone());

    let agent_authority = if paired {
        match super::super::agent_execution::registry(shared) {
            Ok(registry) => registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .retained_agent_authority(terminal_id)
                .unwrap_or_default(),
            Err(_) => Default::default(),
        }
    } else if adoption.is_none() {
        match super::super::agent_execution::registry(shared) {
            Ok(registry) => {
                let mut source = session.clone();
                let proof = shared
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .proof()
                    .clone();
                source.continuity = TerminalContinuity::Live {
                    host_session_id: proof.host_session_id,
                    boot_id: proof.boot_id,
                    host_incarnation: proof.host_incarnation,
                };
                source.resume_hint =
                    crate::model::agent_recovery::observed_hint_from_launch(&source.launch);
                let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
                // A relaunch or recovery names the session it replaces; it
                // inherits what that lineage owns once nothing else of it runs.
                // A session saved before predecessors were recorded names only
                // its root. Its spawn reservation above already shows it
                // starting, so its succession need not.
                let succeeded = session
                    .predecessor
                    .or(session.recovery_origin)
                    .filter(|predecessor| *predecessor != terminal_id)
                    .map_or(Ok(()), |predecessor| {
                        store
                            .succeed(
                                terminal_id,
                                predecessor,
                                session.recovery_origin,
                                |members| {
                                    shared
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner())
                                        .any_live(members)
                                },
                            )
                            .map(drop)
                    });
                drop(store);
                let reservation_eligible = session.predecessor.is_none()
                    && session.recovery_origin.is_none()
                    && session.continuity.live_proof().is_none()
                    && session.launch.arguments.is_empty()
                    && execution_environment.is_none()
                    && execution_recipe.is_none()
                    && directory.is_none()
                    && crate::agent_execution::console_agent(&session.launch).is_none();
                let prepare = || {
                    succeeded.map_err(model_unavailable)?;
                    let effective = execution_recipe.as_ref().unwrap_or(&session.launch);
                    if directory.is_none() {
                        directory = super::super::agent_execution::working_directory::for_launch(
                            &registry,
                            terminal_id,
                            &effective.working_directory,
                        )
                        .map_err(|message| {
                            ProtocolError::new(
                                ProtocolErrorCode::TerminalUnavailable,
                                message,
                                true,
                            )
                        })?
                        .map(|pin| (registry.clone(), pin));
                    }
                    if let Some((_, pin)) = &directory {
                        super::super::account_lifecycle::ensure_launch_at_directory(
                            shared,
                            &effective.working_directory,
                            execution_environment
                                .as_ref()
                                .map(|environment| &environment.0)
                                .unwrap_or(&effective.environment),
                            &crate::account::launch_credential_overrides(effective),
                            execution_environment.is_none(),
                            Some(&pin.directory),
                        )?;
                    }
                    if first_setup {
                        setup_start::confirm(&session.launch)?;
                    }
                    let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
                    if first_setup {
                        store
                            .only_start_authority(source)
                            .map_err(model_unavailable)?
                            .ok_or_else(setup_start::already_started)
                    } else if let Some(owner) = owner {
                        store
                            .fresh_scoped_terminal_authority(source, owner)
                            .map_err(model_unavailable)?
                            .ok_or_else(|| {
                                super::super::agent_execution::terminals::used_terminal_id(
                                    terminal_id,
                                )
                            })
                    } else {
                        store
                            .fresh_terminal_authority(source, reservation_eligible)
                            .map_err(model_unavailable)
                    }
                };
                match prepare() {
                    Ok(authority) => authority,
                    Err(error) => {
                        shared
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .cancel_spawn(terminal_id);
                        return Err(error);
                    }
                }
            }
            Err(error) if owner.is_some() || first_setup => {
                shared
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .cancel_spawn(terminal_id);
                return Err(model_unavailable(error));
            }
            Err(_) => Default::default(),
        }
    } else {
        Default::default()
    };
    let redraw = Arc::new(TerminalRedraw::new(
        Arc::downgrade(shared),
        terminal_id,
        redraw_notifier().cloned(),
    ));
    // Read before the program runs, whose agent could edit what this reads,
    // and kept by its holder for the daemons that take it over.
    let launched_ceiling = {
        use crate::agent_execution::permission::Ceiling;
        let recipe = execution_recipe.as_ref().unwrap_or(&session.launch);
        if adoption.is_some() {
            Ceiling::terminal_taken_up(recipe, held_ceiling)
        } else {
            Ceiling::terminal_launch_snapshot(recipe)
        }
    };
    if let Some(recovery) = &mut holder_recovery {
        recovery.launched_ceiling = launched_ceiling.as_ref().map(Into::into);
    }
    let config = TerminalConfig {
        agent_authority,
        console_startup_owner: (paired
            && crate::agent_execution::console_agent(&session.launch).is_some())
        .then(|| {
            shared
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .proof()
                .clone()
        }),
        columns: options.columns,
        rows: options.rows,
        cell_width_px: options.cell_width_px,
        cell_height_px: options.cell_height_px,
        max_scrollback_bytes: options.max_scrollback_bytes,
        initially_visible: options.initially_visible,
        theme: options.theme,
        minimum_contrast: options.minimum_contrast,
        execution_environment,
        adoption,
        holder_recovery,
        launch_directory: directory.as_ref().map(|(_, pin)| pin.directory.clone()),
        ..TerminalConfig::default()
    };
    let wake_redraw = Arc::clone(&redraw);
    let adopting = config.adoption.is_some();
    let install_ceiling = launched_ceiling.clone();
    let install_options = options.clone();
    let install_environment = retained_environment.clone();
    let install_execution = execution_recipe.clone();
    let install_redraw = redraw.clone();
    let wake = move |wake: crate::terminal::TerminalWake| wake_redraw.publish(wake.generation);
    let install = |handle: &TerminalHandle| {
        if !adopting {
            return Ok(());
        }
        let mut state = shared.lock().unwrap_or_else(|p| p.into_inner());
        // This record, not the returned error, independently owns the
        // exact Handle before its thread may send CommitAdoption.
        state
            .install_startup_parent(
                subscriber,
                install_session,
                handle.clone(),
                false,
                install_execution,
                install_environment,
                install_ceiling,
            )
            .map_err(|error| error.message)?;
        state
            .terminals
            .get_mut(&terminal_id)
            .expect("installed startup owner")
            .options = install_options;
        if !parked {
            state.startup_custody.insert(terminal_id);
        }
        let _ = install_redraw.worker.set(handle.downgrade());
        handle.set_event_observer(move |source, event| {
            install_redraw.record_event(source, event);
        });
        #[cfg(test)]
        if state.test_fail_startup_commit == Some(terminal_id) {
            handle.fail_startup_commit_after_ack_for_test();
        }
        #[cfg(test)]
        if state
            .test_checkpoint_failure_at
            .as_ref()
            .is_some_and(|(id, _)| *id == terminal_id)
        {
            let (_, path) = state.test_checkpoint_failure_at.take().unwrap();
            std::fs::rename(&path, path.with_extension("before-failure.json")).unwrap();
            std::fs::create_dir(&path).unwrap();
        }
        Ok(())
    };
    // Its program can run, and ask for something, before its worker is here.
    let starting = (!adopting).then(|| {
        let presentation = shared.presentation();
        presentation.starting(terminal_id)
    });
    let result = if parked {
        TerminalHandle::spawn_parked_for_update(
            session.clone(),
            config,
            execution_recipe.clone(),
            wake,
            install,
        )
        .map(|(handle, promotion)| (handle, Some(promotion)))
    } else {
        TerminalHandle::spawn_with_execution_installed(
            session.clone(),
            config,
            execution_recipe.clone(),
            wake,
            install,
        )
        .map(|handle| (handle, None))
    };
    let (handle, promotion) = match result {
        Ok(started) => started,
        Err(crate::terminal::TerminalStartError::CustodyRetained { handle, message }) => {
            let mut state = shared.lock().unwrap_or_else(|p| p.into_inner());
            assert!(
                state
                    .terminals
                    .get(&terminal_id)
                    .is_some_and(|record| record.handle.same_worker(&handle)),
                "retained startup must already have its original parent owner"
            );
            state.hold_original(
                terminal_id,
                format!("Terminal {terminal_id} startup is unconfirmed: {message}"),
            );
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                format!(
                    "Terminal startup retained original ownership; inspect/List and explicitly Close its original actor: {message}"
                ),
                false,
            ));
        }
        Err(error) => {
            let mut state = shared.lock().unwrap_or_else(|p| p.into_inner());
            if adopting {
                state.settle_startup_custody(&terminal_id);
                if state.remove_terminal_record(terminal_id).is_some()
                    && let Some(courier) = state.services.mailbox()
                {
                    courier.wake();
                }
            }
            drop(state);
            shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .cancel_spawn(terminal_id);
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                error.to_string(),
                true,
            ));
        }
    };
    if let Some((registry, opened)) = &directory
        && let Err(error) = opened.started(registry)
    {
        tracing::warn!(%terminal_id, %error, "The agent's terminal directory was not recorded");
    }
    // Bind before publishing the Host record. Pre-binding captures are covered
    // by the initial Spawn snapshot and acknowledge below, never by an ID lookup.
    let _ = redraw.worker.set(handle.downgrade());
    let output_host = Arc::downgrade(shared);
    handle
        .set_output_observer(move |sequence| broadcast_output(&output_host, terminal_id, sequence));

    #[cfg(test)]
    if let Some(hook) = BEFORE_TERMINAL_IS_HERE.with(|slot| slot.borrow_mut().take()) {
        hook();
    }
    let redraw_handle = handle.clone();
    {
        let mut state = shared.lock().unwrap_or_else(|p| p.into_inner());
        if !adopting
            && let Err(error) = state.install_startup_parent(
                subscriber,
                registered_session,
                handle.clone(),
                false,
                execution_recipe.clone(),
                retained_environment,
                launched_ceiling,
            )
        {
            drop(state);
            let _ = handle.shutdown();
            return Err(error);
        }
        let record = state
            .terminals
            .get_mut(&terminal_id)
            .expect("installed original parent");
        record.options = options.clone();
        if execution_recipe.is_some() && record.set_resume_hint(session.resume_hint.as_deref()) {
            let handle = record.handle.clone();
            state
                .presentation
                .set_resume_hint(terminal_id, &handle, session.resume_hint.clone());
            state.inventory_generation += 1;
        }
        state.publication_pending.insert(
            terminal_id,
            PendingPublication {
                handle: handle.clone(),
                source: original_reservation.unwrap_or_else(|| session.clone()),
                pane: pending_pane,
                original: if parked {
                    PublicationSource::AfterSelection
                } else {
                    PublicationSource::Observed(publication_source)
                },
                reservation: pending_reservation,
                #[cfg(target_os = "linux")]
                deferred_workspace,
            },
        );
    }
    drop(starting);
    let activity_wake = Arc::clone(shared.agent_activity_wake());
    redraw_handle.set_agent_process_observer(move || activity_wake.notify());
    redraw_handle.set_event_observer(move |handle, event| {
        redraw.record_event(handle, event);
    });

    if let Some(promotion) = promotion {
        #[cfg(target_os = "macos")]
        {
            let mut state = shared.lock().unwrap_or_else(|p| p.into_inner());
            let update = state
                .parked_update
                .as_mut()
                .expect("the installed update owns this terminal reservation");
            update.promotions.insert(terminal_id, promotion);
            state.sync_parked_update_lifecycle();
            let descriptor =
                DescriptorProjection::new(state.descriptor(0, terminal_id)?, &redraw_handle);
            drop(state);
            return Ok((descriptor.resolve_transcript(), redraw_handle));
        }
        #[cfg(not(target_os = "macos"))]
        {
            drop(promotion);
            unreachable!("only installed Darwin updates park terminal adoption");
        }
    }

    #[cfg(target_os = "linux")]
    if deferred_workspace {
        let mut state = shared.lock().unwrap_or_else(|p| p.into_inner());
        // The exact holder committed adoption. SQL is only needed to publish
        // its new binding; it cannot grant or revoke this worker's custody.
        state.settle_startup_custody(&terminal_id);
        let descriptor =
            DescriptorProjection::new(state.descriptor(0, terminal_id)?, &redraw_handle);
        drop(state);
        return Ok((descriptor.resolve_transcript(), redraw_handle));
    }

    super::super::torture_fault::hit_if(
        !adopting,
        super::super::torture_fault::TERMINAL_SPAWN_AFTER_HOLDER_BEFORE_PUBLISH,
    );
    let descriptor = match publish_installed_terminal(
        shared,
        subscriber,
        terminal_id,
        &handle,
        &options,
    ) {
        Ok(descriptor) => descriptor.resolve_transcript(),
        Err(error) => {
            // Starting has effects even when SQL refuses publication. Keep this
            // exact parent for inspect/explicit Close and an idempotent repair.
            tracing::warn!(%terminal_id, message=%error.message, "terminal source publication retained its original worker");
            return Err(error);
        }
    };
    Ok((descriptor, redraw_handle))
}

pub(super) fn publish_installed_terminal(
    shared: &SharedHost,
    client: Option<ClientId>,
    id: TerminalId,
    expected: &TerminalHandle,
    options: &TerminalSpawnOptions,
) -> Result<DescriptorProjection, ProtocolError> {
    let writer = super::super::workspace::writer(shared);
    #[cfg(test)]
    let writer = writer.ok();
    #[cfg(not(test))]
    let writer = Some(writer?);
    // Dropped after the host's guard below, so what it commits is synced once
    // neither is locked.
    let mut registry = writer
        .as_deref()
        .map(super::super::model::Registry::lock_syncing_late);
    #[cfg(target_os = "macos")]
    let reads_selected_source = shared
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .publication_pending
        .get(&id)
        .is_some_and(|pending| {
            pending.handle.same_worker(expected)
                && matches!(pending.original, PublicationSource::AfterSelection)
        });
    #[cfg(target_os = "macos")]
    let selected_source = if reads_selected_source {
        registry
            .as_deref()
            .map(|registry| registry.terminal_publication_source(id))
            .transpose()
            .map_err(model_unavailable)?
            .flatten()
    } else {
        None
    };
    #[cfg(not(target_os = "macos"))]
    let selected_source = None;
    // Writer admission precedes resident serialization, including repair.
    let sql = registry
        .as_deref_mut()
        .map(|r| r.source_admission())
        .transpose()
        .map_err(model_unavailable)?;
    let mut state = shared.lock().unwrap_or_else(|p| p.into_inner());
    let pending = state
        .publication_pending
        .get(&id)
        .filter(|p| p.handle.same_worker(expected))
        .ok_or_else(|| not_found(id))?;
    let original = match pending.original {
        PublicationSource::Observed(original) => original,
        PublicationSource::AfterSelection => selected_source,
    };
    let pane = pending.pane;
    if let (Some(reservation), Some(sql)) = (&pending.reservation, &sql) {
        reservation.validate(sql)?;
    }
    if state.shutting_down()
        || state.ordinary_exit_cleanup_pending()
        || !state
            .terminals
            .get(&id)
            .is_some_and(|r| r.handle.same_worker(expected))
    {
        return Err(not_found(id));
    }
    let mut canonical = state.descriptor_as(false, id)?.session;
    // A holder that was never told its conversation leaves what its pane last
    // recorded, and before that what its launch names.
    let mut adopted_hint = None;
    if expected.was_adopted() && canonical.resume_hint.is_none() {
        if let Some(sql) = &sql {
            adopted_hint = sql
                .saved_terminal_resume_hint(&canonical)
                .map_err(model_unavailable)?;
        }
        adopted_hint = adopted_hint
            .or_else(|| crate::model::agent_recovery::observed_hint_from_launch(&canonical.launch));
    }
    if let Some(hint) = adopted_hint {
        canonical.resume_hint = Some(hint.clone());
        if let Some(record) = state.terminals.get_mut(&id)
            && record.handle.same_worker(expected)
        {
            record.set_resume_hint(Some(&hint));
        }
        state.presentation.set_resume_hint(id, expected, Some(hint));
    }
    let basis = crate::workspace_model::views::TerminalRemovalBasis::Worker {
        owner: state.proof().clone(),
        instance: expected.execution_instance(),
    };
    let started = std::time::Instant::now();
    let (permit, edges) = match sql {
        Some(sql) => {
            sql.publish(&canonical, &basis, pane, original)
                .map_err(|error| match error {
                    super::super::model::EditError::RemovalConflict
                    | super::super::model::EditError::SourceConflict => pending_save_conflict(),
                    error => model_unavailable(error.into()),
                })?
        }
        #[cfg(test)]
        None => (
            super::super::model::terminal_sources::PublishedTerminal::fixture(),
            Vec::new(),
        ),
        #[cfg(not(test))]
        None => return Err(missing_registry()),
    };
    tracing::debug!(target: "cagents::pane_open", stage = "terminal_published", terminal = %id, elapsed_us = started.elapsed().as_micros());
    let _permit = permit;
    state
        .published_terminal_workers
        .observe(id, expected.execution_instance());
    if let Some(client) = client {
        // Until now the spawning client was attached hidden, so a redraw or
        // another client may have hidden the worker meanwhile. Apply the
        // published visibility as `attach` does, or a hidden worker captures
        // nothing more until it exits.
        state.presentation.attach_published(
            client,
            id,
            expected,
            if options.initially_visible {
                TerminalVisibility::Visible
            } else {
                TerminalVisibility::Hidden
            },
        );
        state.publish_worker(client, id);
    }
    let descriptor =
        DescriptorProjection::new(state.descriptor(client.unwrap_or(0), id)?, expected);
    for (edit, receipt) in edges {
        state.announce_model_edit(0, receipt.sequence, &edit, &receipt.effects);
    }
    state.publication_pending.remove(&id);
    state.settle_startup_custody(&id);
    // Spawn/attachment responses carry the initial grid. A persistence-only
    // retry returns Accepted and grants no new snapshot acknowledgement.
    if client.is_some() {
        expected.acknowledge_redraw(expected.generation());
    }
    Ok(descriptor)
}

pub(crate) fn send_error(error: TerminalSendError) -> ProtocolError {
    match error {
        TerminalSendError::Full => ProtocolError::new(
            ProtocolErrorCode::QueueFull,
            "the terminal command queue is full",
            true,
        ),
        TerminalSendError::Closed => ProtocolError::terminal_input_worker_closed(),
        TerminalSendError::PasteTooLarge(bytes) => ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            format!(
                "terminal paste of {bytes} bytes exceeds the {}-byte limit",
                crate::terminal_ipc::MAX_INPUT_BYTES
            ),
            false,
        ),
    }
}

pub(in crate::host) fn validate_launch(session: &TerminalSession) -> Result<(), ProtocolError> {
    if session.launch.program.is_empty() {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "the launch program must not be empty",
            false,
        ));
    }
    if !session.launch.working_directory.is_absolute() {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "the launch working directory must be absolute",
            false,
        ));
    }
    Ok(())
}

pub(in crate::host) fn validate_spawn_options(
    options: &TerminalSpawnOptions,
) -> Result<(), ProtocolError> {
    if !(1..=1000).contains(&options.columns)
        || !(1..=500).contains(&options.rows)
        || !(1..=4096).contains(&options.cell_width_px)
        || !(1..=4096).contains(&options.cell_height_px)
        || options.max_scrollback_bytes > TerminalConfig::MAX_SCROLLBACK_BYTES
    {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "terminal dimensions or scrollback are outside supported bounds",
            false,
        ));
    }
    Ok(())
}
