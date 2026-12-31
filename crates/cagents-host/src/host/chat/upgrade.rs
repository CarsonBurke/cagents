//! Host chat upgrade resolution, provider launch path helpers, and upgrade checkpoint restore.

use super::*;

pub(in crate::host) fn resolve_upgrade(
    host: &SharedHost,
    source: &Session,
) -> Result<Session, ProtocolError> {
    let (sources, evidence, session, history) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&source.id).ok_or_else(|| unavailable(
            state.native_adoption_failures.get(source).unwrap_or(
                "The exact upgraded provider is unavailable. Its recovery evidence was retained; reopen this conversation from the provider's saved sessions."
            )))?;
        // A helper that outlived its agent still has the chat to show, however
        // the agent ended. Opening it starts nothing.
        if !record.handle().owns_work()
            && !record.handle().is_read_only_history()
            && !super::keeps_ended(&record.handle())
        {
            return Err(unavailable(
                "Restored native provider has closed; no writer was restarted",
            ));
        }
        let session = record.current_session();
        (
            state.upgrade_chats.get(&source.id).cloned(),
            state.upgrade_evidence.get(),
            session,
            record.handle().is_read_only_history(),
        )
    };
    if history {
        // The window may know the original canonical source or a previous
        // daemon's read-only projection. Prove either against the same saved
        // pane before resolving the current reader.
        if let Ok(registry) = super::super::agent_execution::registry(host)
            && let Some(mut projected) = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .stopped_automation_history(source)
                .map_err(retryable_unavailable)?
        {
            projected.proof = session.proof.clone();
            projected.native_continuity = chat::NativeContinuity::ReconnectOnly;
            if projected == session {
                return Ok(session);
            }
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

pub(in crate::host) fn paired_upgrade_recipe(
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
    if !launch.resumes_in_terminal(&recipe) {
        return Err("The confirmed Codex source account or launch changed before upgrade".into());
    }
    // A checkpoint names the launch as recorded, the form every version reads.
    // This version leaves the permission options out as it restores it.
    launch
        .terminal_recipe()
        .ok_or_else(|| "The confirmed Codex source has no exact recipe".into())
}

pub(super) fn restore_selection(
    handle: &crate::terminal::TerminalHandle,
    launch: &chat::Launch,
    deadline: Instant,
) -> Result<PendingBinding, String> {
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
            && crate::model::agent_recovery::resume_recipe(&process.recovery)
                .is_some_and(|recipe| launch.resumes_in_terminal(&recipe))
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
pub(super) fn sourceless_environment(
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
pub(super) fn take_current_session(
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
pub(super) fn prepare_native_process_launch(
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
    process_launch
        .recipe
        .environment
        .retain(|name, _| !process_launch.recipe.unset_environment.contains(name));
    // Every chat is prepared here, whichever window, agent, automation or
    // device asked for it, so one rule decides for all of them.
    if launch.provider == Provider::Claude {
        process_launch.recipe.unset_environment.extend(
            crate::account::probe::shell_key::withhold(&mut process_launch.recipe.environment)
                .into_iter()
                .map(str::to_owned),
        );
    }
    Ok(process_launch)
}

#[cfg(target_os = "linux")]
pub(super) fn daemon_shell_search_path(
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

/// Resolve the launch search path and return its baseline for upgrade checks.
#[cfg(target_os = "linux")]
pub(super) fn resolve_provider_path(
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
pub(super) fn combined_login_search_path(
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
pub(in crate::host) fn record_agent_search_path(launch: &mut chat::Launch) {
    if launch.recipe.unset_environment.contains("PATH") {
        return;
    }
    let shell = daemon_shell_search_path(None, true);
    // Without the shell's word, a path already chosen for it stands.
    if crate::account::probe::shell_search_path().is_none()
        && launch.recipe.environment.contains_key("PATH")
    {
        return;
    }
    let path = shell.and_then(|shell| {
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
pub(in crate::host) fn record_agent_login_path(
    launch: &mut chat::Launch,
) -> Result<(), ProtocolError> {
    let Some(login) = crate::account::probe::current_search_path() else {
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
pub(super) fn upgrade_environment(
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

pub(in crate::host) fn validate_upgrade_environment(
    launch: &chat::Launch,
    hosted_source: bool,
    handle: &Handle,
) -> Result<(), String> {
    if handle.native_continuity().retains_provider() {
        // The authenticated holder retains the original execution environment;
        // a successor reconnects and never recreates it from daemon defaults.
        return Ok(());
    }
    let mut restored = upgrade_environment(
        launch,
        hosted_source,
        crate::model::agent_recovery::fresh_native_environment(launch.provider, false),
    )?;
    // One started before cagents held back the credentials it inherited goes
    // on without them, on its account's own sign-in.
    let mut running = handle.recovery_environment();
    if launch.provider == Provider::Claude {
        crate::account::probe::shell_key::withhold(&mut running);
        // One on an added account goes on without the gateway or cloud
        // provider cagents was started with.
        crate::account::shell_route::set_aside(&launch.recipe, [&mut running, &mut restored]);
    }
    if !crate::account::same_execution_settings(&running, &restored) {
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
pub(in crate::host) fn restored_terminal_source(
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

/// What a replay records for a paired terminal that no longer runs.
fn lost_terminal(launch: &chat::Launch) -> Option<crate::model::TerminalContinuity> {
    Some(crate::model::TerminalContinuity::RelaunchAvailable {
        recipe: launch.terminal_recipe()?,
        last_exit: None,
    })
}

/// Whether `started` is exactly what [`restore_upgrade`] makes of `saved`, a
/// chat with its conversation's ID, in another daemon. Beside that daemon's
/// proof, a replay rewrites only a paired terminal's continuity and, if no such
/// terminal runs, the listener that a legacy Codex recipe names.
pub(in crate::host) fn replays(
    started: &Session,
    saved: &Session,
    listeners: &CodexListenerRoots,
) -> bool {
    let Some(proof) = started
        .proof
        .as_ref()
        .filter(|proof| proof.is_complete() && saved.proof.as_ref() != Some(*proof))
    else {
        return false;
    };
    let mut replayed = saved.clone();
    replayed.proof = Some(proof.clone());
    let hosted = started
        .terminal
        .as_ref()
        .map(|terminal| &terminal.continuity)
        .filter(|continuity| continuity.live_proof().as_ref() == Some(proof));
    if let Some(terminal) = replayed.terminal.as_mut() {
        let Some(continuity) = hosted.cloned().or_else(|| lost_terminal(&replayed.launch)) else {
            return false;
        };
        terminal.continuity = continuity;
    }
    if hosted.is_none() {
        listeners.claim(&mut replayed, proof);
    }
    replayed == *started
}

pub(in crate::host) fn restore_upgrade(
    host: &SharedHost,
    saved: &crate::upgrade::handoff::Chat,
) -> Result<(), String> {
    restore_upgrade_with_queue_budget(host, saved, &UpgradeRestoreQueueBudget::default())
}

pub(in crate::host) fn restore_upgrade_with_queue_budget(
    host: &SharedHost,
    saved: &crate::upgrade::handoff::Chat,
    queue_budget: &UpgradeRestoreQueueBudget,
) -> Result<(), String> {
    if saved.source.native_continuity.retains_provider() {
        native_recovery::restore_without_snapshot(host, &saved.source)?;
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
                terminal.continuity =
                    lost_terminal(&session.launch).ok_or("Native exact recipe unavailable")?;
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
        record.handle()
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
    {
        let mut stream = record.stream();
        stream.subscribers.remove(&0);
        stream.observations.remove(&0);
    }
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
pub(in crate::host) fn stop_failed_upgrade_restore(
    host: &SharedHost,
    saved: &crate::upgrade::handoff::Chat,
    preserve_notices: bool,
) -> Result<(), String> {
    let id = saved.source.id;
    let (target, terminal, session) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&id);
        let session = record
            .map(|record| record.session())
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
        super::super::agent_execution::flush_observations(host, id, target.instance)?;
        if handle.actor_identity().is_some() {
            // The previous agent binding still belongs to the checkpoint.
            retained_actor::finish_failed_upgrade_restart(host, handle, &session)?;
            super::super::agent_execution::registry(host)?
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
            if !preserve_notices && let Some(notifications) = state.services.notifications() {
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

pub(in crate::host) fn owns_codex_listener(session: &Session) -> bool {
    session.owns_codex_listener()
}

/// Check a paired managed presentation before the terminal worker itself can
/// stop. This is read-only; the actor path repeats its checks after teardown.
pub(in crate::host) fn preflight_for_terminal_close(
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
                (record.session().launch.provider == Provider::Codex
                    || record.owns_execution_console())
                    && record
                        .session()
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
                Ok(record.session())
            })
            .transpose()?
    };
    if let Some(source) = source {
        super::super::agent_execution::preflight_retirement(host, &source).map_err(unavailable)?;
    }
    Ok(())
}

/// Close only the actor inspected before leaving the host lock. A replacement
/// with the same durable ID must not be stopped or retired by an old receipt.
pub(in crate::host) fn close_terminal_actor(
    host: &SharedHost,
    terminal_id: TerminalId,
    handle: &Handle,
) -> Result<(), ProtocolError> {
    let (owners, closing) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = state
            .chats
            .get(&terminal_id)
            .filter(|record| record.handle().same_attachment(handle))
        else {
            // An old close receipt has no authority over a new attachment.
            return Ok(());
        };
        let owners = paired_close::Owners::capture(&state, record)?;
        let closing = capacity::Reservation::closing(host, &mut state, &owners.target.source)?;
        (owners, closing)
    };
    super::super::agent_execution::preflight_retirement(host, &owners.target.source)
        .map_err(unavailable)?;
    owners.close(host, &closing, None)?;
    owners.require_current(host, &closing)?;
    // A holder that died before its Release left the allocation behind.
    let _ = return_listener_allocation(&owners.target.source);
    // Preserve the exact closed owners until durable execution retirement succeeds.
    super::super::agent_execution::retired(host, &owners.target.source).map_err(unavailable)?;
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
    super::super::state::retire_recovered_upgrade_chat(host, terminal_id);
    Ok(())
}
