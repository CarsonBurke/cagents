//! Daemon upgrade preparation, terminal carrying, and checkpoint restore for [`HostState`].

use super::*;
use crate::diagnostics::{AdoptionProblem as Problem, AdoptionStep as Step};

/// A confirmed preparation's refusal, as the update should take it. Its
/// capability is minted by the same request, so an inventory that moved
/// since, as when a turn the update interrupted ends its background tasks, is
/// busy: nothing is saved yet, and the update asks again with a fresh
/// capability, which is checked against what the person confirmed.
pub(in crate::host) fn confirmed_preparation_refusal(error: ProtocolError) -> ProtocolError {
    if error.message == INVENTORY_CHANGED {
        tracing::info!("update preparation retries after the inventory moved");
        ProtocolError::daemon_busy()
    } else {
        error
    }
}

/// Busy, retried by the update, because a terminal's input has yet
/// to reach its program; `refusal` says which terminal, should the update
/// stop retrying.
pub(in crate::host) fn terminal_input_busy(refusal: String) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::DaemonBusy, refusal, true)
}

pub(super) fn terminal_preparation_refusal(
    refusal: crate::terminal::InputHandoffRefusal,
) -> ProtocolError {
    if refusal.is_settling() {
        tracing::info!(%refusal, "update preparation waits for terminal input to settle");
        terminal_input_busy(refusal.to_string())
    } else {
        upgrade_error(refusal.to_string())
    }
}

pub(super) fn upgrade_error(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
}

/// How an upgrade restarts an agent it cannot resume exactly. Only an agent
/// its provider says has no conversation yet starts a fresh one; any other
/// reopens the provider's resume picker, so a conversation the agent moved to
/// without cagents seeing it is still one choice away rather than lost.
pub(super) fn upgrade_relaunch(
    agent: &crate::model::agent_recovery::AgentProcess,
) -> Option<(crate::model::LaunchRecipe, &'static str)> {
    use crate::model::agent_recovery;
    if agent_recovery::fresh_omp_session(agent).is_some() {
        return agent_recovery::fresh_recipe(&agent.recovery).map(|recipe| (recipe, "fresh"));
    }
    agent_recovery::picker_recipe(&agent.recovery).map(|recipe| (recipe, "resume picker"))
}

/// Names a terminal whose running job would be lost by the upgrade: what is
/// running, where, and which terminal it is, so the user can find it in the
/// sidebar without opening each one.
pub(super) fn describe_upgrade_blocker(source: &TerminalSession) -> String {
    let launch = &source.launch;
    let mut command = launch.program.clone();
    for argument in &launch.arguments {
        command.push(' ');
        command.push_str(argument);
    }
    format!(
        "{command} in {} (terminal {})",
        launch.working_directory.display(),
        source.id
    )
}

pub(super) fn upgrade_blockers_message(blockers: &[String], relaunch_agents: bool) -> String {
    // "Active work" is narrower than it sounds, and the message says so: the
    // session's process cannot be resumed after the daemon restarts, only
    // started again, and the upgrade will not make that choice for the user.
    let mut message = String::from(
        "These active terminals cannot be checkpointed automatically. The updater can stop the terminal service after listing the affected work for confirmation.",
    );
    message.push_str(if relaunch_agents {
        " These jobs require the stopped-pane fallback:"
    } else {
        " These sessions require the stopped-pane fallback:"
    });
    for blocker in blockers {
        message.push_str("\n  ");
        message.push_str(blocker);
    }
    message
}

/// Caller holds control_gate throughout reversible snapshots and durable commit.
pub(in crate::host) fn prepare_upgrade(
    host: &SharedHost,
    capability: ShutdownCapability,
    relaunch_agents: bool,
) -> Result<(u64, u64), ProtocolError> {
    let holders = holder_directory()
        .inspect_err(|error| {
            tracing::warn!(%error, "no directory for holders; upgrade restarts every terminal")
        })
        .ok();
    prepare_upgrade_with_policy(
        host,
        capability,
        relaunch_agents,
        holders.as_deref(),
        crate::upgrade::handoff::Store::discover,
    )
}

/// Typed update consent promises that carried processes continue. Refuse an
/// unavailable preservation boundary rather than silently choosing relaunch.
pub(in crate::host) fn prepare_preserving_upgrade(
    host: &SharedHost,
    capability: ShutdownCapability,
    relaunch_agents: bool,
) -> Result<(u64, u64), ProtocolError> {
    let holders = holder_directory().map_err(upgrade_error)?;
    prepare_upgrade_with_carry_policy(
        host,
        capability,
        relaunch_agents,
        Some(&holders),
        true,
        crate::upgrade::handoff::Store::discover,
    )
}

pub(super) fn validate_terminal_upgrade_environment(
    recipe: &crate::model::LaunchRecipe,
    execution: &crate::terminal_ipc::ChatExecutionEnvironment,
) -> Result<(), ProtocolError> {
    let provider = crate::agent::Provider::from_program(&recipe.program).ok_or_else(|| {
        upgrade_error("Cannot verify the returned terminal's execution environment for upgrade")
    })?;
    let mut restored = crate::model::agent_recovery::fresh_native_environment(provider, false);
    restored.extend(recipe.environment.clone());
    recipe.withhold_environment(&mut restored);
    if !crate::account::same_execution_settings(&execution.0, &restored) {
        return Err(upgrade_error(
            "Terminal execution environment cannot survive daemon upgrade without losing selected credentials or account settings. The updater can restore this terminal stopped after confirmation; no source was stopped",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod terminal_upgrade_environment_tests {
    use super::super::*;

    fn antigravity() -> crate::model::LaunchRecipe {
        crate::model::LaunchRecipe {
            program: "agy".into(),
            arguments: Vec::new(),
            working_directory: "/".into(),
            environment: [("AGY_SETTING".to_owned(), "chosen".to_owned())].into(),
            unset_environment: Default::default(),
        }
    }

    #[test]
    fn an_antigravity_chat_returned_to_its_terminal_survives_an_upgrade() {
        let recipe = antigravity();
        let mut fresh = crate::model::agent_recovery::fresh_native_environment(
            crate::agent::Provider::Antigravity,
            false,
        );
        fresh.extend(recipe.environment.clone());
        // Returned before cagents pinned Antigravity's sign-in to a file.
        let unpinned = crate::terminal_ipc::ChatExecutionEnvironment(fresh.clone());
        validate_terminal_upgrade_environment(&recipe, &unpinned).unwrap();
        // Returned from a chat that ran with it pinned.
        let mut pinned = fresh.clone();
        crate::account::pin_credential_storage(
            crate::agent::Provider::Antigravity,
            &mut pinned,
            &mut Default::default(),
        );
        assert_ne!(pinned, fresh);
        let pinned = crate::terminal_ipc::ChatExecutionEnvironment(pinned);
        validate_terminal_upgrade_environment(&recipe, &pinned).unwrap();
        // Anything else that differs still refuses the upgrade.
        let mut changed = pinned.0.clone();
        changed.insert("AGY_SETTING".into(), "other".into());
        let changed = crate::terminal_ipc::ChatExecutionEnvironment(changed);
        assert!(validate_terminal_upgrade_environment(&recipe, &changed).is_err());
    }
}

#[cfg(test)]
pub(in crate::host) fn prepare_upgrade_with(
    host: &SharedHost,
    capability: ShutdownCapability,
    discover: impl FnOnce() -> Result<crate::upgrade::handoff::Store, String>,
) -> Result<(u64, u64), ProtocolError> {
    prepare_upgrade_with_policy(host, capability, false, None, discover)
}

/// `holders` is where carried terminals' holders wait; without it, every
/// terminal is restarted as it was before carrying.
pub(super) fn prepare_upgrade_with_policy(
    host: &SharedHost,
    capability: ShutdownCapability,
    relaunch_agents: bool,
    holders: Option<&std::path::Path>,
    discover: impl FnOnce() -> Result<crate::upgrade::handoff::Store, String>,
) -> Result<(u64, u64), ProtocolError> {
    prepare_upgrade_with_carry_policy(host, capability, relaunch_agents, holders, false, discover)
}

/// The most preparation waits for retained helpers to report their state
/// before it checkpoints them. A responsive helper answers in milliseconds;
/// the legacy `PrepareUpgrade` caller waits only seconds for the whole reply.
const RETAINED_REFRESH_BUDGET: Duration = Duration::from_secs(1);

/// Brings each retained provider's cached state up to its helper's before
/// preparation checkpoints the conversation it confirmed.
///
/// The `cagents-actor-proxy` thread publishes that state on its own schedule,
/// so a conversation the helper confirmed moments ago may not be cached yet.
/// Preparation then checkpointed the older identity, the proxy published the
/// newer one, and the comparison after preservation refused the update
/// (#8715). Refreshing makes the checkpoint the helper's own report as of now.
///
/// A refresh is a helper round trip whose publication runs callbacks that
/// take the host lock, so this runs before preparation takes that lock. The
/// helpers answer concurrently under one deadline, so a stuck helper neither
/// delays preparation past the budget nor keeps the others from refreshing.
/// It never refuses the update: a helper that cannot answer keeps its last
/// published state, which is what preparation used before, and the
/// comparison after preservation still checks it.
fn refresh_retained_chats(
    host: &SharedHost,
    capability: &ShutdownCapability,
) -> Result<(), ProtocolError> {
    let handles = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        // Refused requests do not reach a helper.
        state
            .validate_upgrade_capability(capability, Instant::now())
            .map_err(upgrade_error)?;
        state
            .chats
            .iter()
            .filter_map(|(&id, record)| {
                let handle = record.handle();
                (handle.is_remote() && handle.owns_work()).then_some((id, handle))
            })
            .collect::<Vec<_>>()
    };
    let deadline = Instant::now() + RETAINED_REFRESH_BUDGET;
    // A refresh publishes through the daemon's notify callbacks. Should one
    // panic, that is logged here rather than unwound into the update.
    let refresh = |id: TerminalId, handle: &crate::chat::runtime::Handle| {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            handle.refresh_retained_state_until(deadline)
        })) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(chat = %id, %error,
                "could not refresh a retained provider before checkpointing it; the update uses its last published state"),
            Err(_) => tracing::error!(chat = %id,
                "refreshing a retained provider panicked; the update uses its last published state"),
        }
    };
    std::thread::scope(|scope| {
        for (id, handle) in &handles {
            let spawned = std::thread::Builder::new()
                .name("cagents-update-refresh".into())
                .spawn_scoped(scope, move || refresh(*id, handle));
            if let Err(error) = spawned {
                tracing::warn!(chat = %id, %error, "refreshing a retained provider on the preparing thread");
                refresh(*id, handle);
            }
        }
    });
    Ok(())
}

pub(super) fn prepare_upgrade_with_carry_policy(
    host: &SharedHost,
    capability: ShutdownCapability,
    relaunch_agents: bool,
    holders: Option<&std::path::Path>,
    require_continuity: bool,
    discover: impl FnOnce() -> Result<crate::upgrade::handoff::Store, String>,
) -> Result<(u64, u64), ProtocolError> {
    use crate::upgrade::handoff::{Carried, Chat, Checkpoint, Terminal};
    // What can stop a carry is checked now, while the upgrade can still be
    // refused: past this point a terminal that fails to carry is lost if a
    // restart cannot stand in for its running job.
    let holders = if require_continuity {
        let holders = holders.ok_or_else(|| {
            upgrade_error(
                "No terminal preservation directory is available; update was not committed",
            )
        })?;
        crate::secure_file::prepare_private_directory(holders).map_err(|error| {
            upgrade_error(format!(
                "Cannot prepare terminal preservation: {error}; update was not committed"
            ))
        })?;
        Some(holders)
    } else {
        holders.filter(|holders| {
            crate::secure_file::prepare_private_directory(holders)
                .inspect_err(|error| {
                    tracing::warn!(holders = %holders.display(), %error,
                    "cannot prepare the holders' directory; upgrade restarts every terminal")
                })
                .is_ok()
        })
    };
    refresh_retained_chats(host, &capability)?;
    #[cfg(target_os = "macos")]
    let mut native_releases = Vec::new();
    let (proof, terminals, carried, mut chats, paired_codex) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .validate_upgrade_capability(&capability, Instant::now())
            .map_err(upgrade_error)?;
        confirm_ended_providers(&state).map_err(upgrade_error)?;
        // A receipt is retained so a window that has not saved its replacement
        // can still replay it, which is worth refusing an upgrade for while the
        // window can still act. Nothing ever released a receipt whose window
        // stopped acting, so one discarded card left this daemon unable to
        // checkpoint for the rest of its life, and terminating every hosted
        // session became the only way to install a new build. The receipt is
        // left in place rather than deleted here: the checkpoint can still fail
        // below, and a daemon that keeps running keeps its evidence replayable.
        let now = Instant::now();
        if state
            .chat_handoffs
            .values()
            .any(|receipt| !receipt.unacknowledgeable(now))
        {
            return Err(upgrade_error(
                "A native-to-terminal handoff is not durably acknowledged and cannot be checkpointed",
            ));
        }
        for (chat, receipt) in &state.chat_handoffs {
            tracing::warn!(
                chat = %chat,
                terminal = %receipt.replacement().id,
                "checkpointing past a native-to-terminal handoff no client acknowledged"
            );
        }
        if state
            .chats
            .values()
            .any(|record| record.returning_terminal())
        {
            return Err(upgrade_error(
                "A native-to-terminal replacement is still pending and cannot be checkpointed",
            ));
        }
        // A durable native holder also keeps its paired terminal alive. Its
        // exact environment remains only in the two holders' private memory.
        let carries = |id: &TerminalId, record: &TerminalRecord| {
            holders.is_some() && state.terminal_keeps_running(id, record)
        };
        let carried = state
            .terminals
            .iter()
            .filter(|(id, record)| !record.handle.is_completed() && carries(id, record))
            .map(|(&id, record)| {
                let mut options = record.options.clone();
                options.initially_visible = false;
                Ok(Carried {
                    source: state.descriptor(0, id)?.session,
                    previous_sources: record.upgrade_sources.clone(),
                    relaunches: record.upgrade_relaunches.clone(),
                    options,
                })
            })
            .collect::<Result<Vec<_>, ProtocolError>>()?;
        let terminals = state
            .terminals
            .iter()
            .filter(|(id, record)| !record.handle.is_completed() && !carries(id, record))
            .map(|(&id, record)| {
                if let Some(execution) = &record.execution_environment {
                    validate_terminal_upgrade_environment(&record.session.launch, execution)?;
                }
                Ok((
                    state.descriptor(0, id)?.session,
                    record.handle.clone(),
                    record.options.clone(),
                    record.upgrade_sources.clone(),
                    record.upgrade_relaunches.clone(),
                    record.execution_environment.clone(),
                ))
            })
            .collect::<Result<Vec<_>, ProtocolError>>()?;
        let mut chats = Vec::new();
        let mut paired_codex = BTreeMap::new();
        for (&id, record) in state
            .chats
            .iter()
            .filter(|(_, record)| record.handle().owns_work())
        {
            // Nothing of an ended provider is left to checkpoint: its window
            // restarts the saved conversation, as after any daemon restart.
            if state.provider_ended(id, record) {
                continue;
            }
            if record.handle().is_completed() {
                return Err(upgrade_error(
                    "A native provider stopped but may still hold unconfirmed work and cannot be checkpointed",
                ));
            }
            let mut source = record.session();
            source.native_continuity = record.handle().native_continuity();
            if source.native_continuity.retains_provider() {
                source.launch.session_id = record.handle().confirmed_session_id();
                // This is an issued descriptor, including after a provider
                // changed its thread. Only the separate effective launch below
                // may normalize resume argv for that confirmed identity.
            }
            let mut launch = source.launch.clone();
            launch.session_id = record.handle().confirmed_session_id();
            // An interrupt-driven reset rotates the live conversation past
            // the originally launched resume ID. The confirmed identity is
            // the provider's own report, so record it in the recipe too —
            // otherwise the checkpoint neither validates nor restarts the
            // final conversation.
            crate::chat::protocol::align_resume_identity(&mut launch).map_err(upgrade_error)?;
            if launch.terminal_recipe().is_none()
                && !source.native_continuity.is_supported_retained_actor()
            {
                return Err(upgrade_error(format!(
                    "Native chat {} has no exact resumable conversation; wait for provider initialization or close it explicitly",
                    source.id
                )));
            }
            crate::upgrade::handoff::validate_chat_source(&source, &launch)
                .map_err(|reason| upgrade_error(format!(
                    "Native chat {} cannot migrate: {reason}. Its existing provider remains active.", source.id
                )))?;
            // The successor restarts this conversation from its terminal only
            // if that terminal is checkpointed, which a completed one is not,
            // and is restored first, which it is not for a conversation that
            // owns its Codex listener.
            let hosted_source = !super::super::chat::owns_codex_listener(&source)
                && state
                    .terminals
                    .get(&source.id)
                    .is_some_and(|terminal| !terminal.handle.is_completed());
            super::super::chat::validate_upgrade_environment(
                &launch,
                hosted_source,
                &record.handle(),
            )
            .map_err(upgrade_error)?;
            let carried = state
                .terminals
                .get(&source.id)
                .is_some_and(|terminal| carries(&source.id, terminal));
            if let Some(selected) = state
                .paired_codex_source(&source, &launch, record, carried, |terminal| {
                    terminal.handle.observe_agent_process()
                })
                .map_err(upgrade_error)?
            {
                paired_codex.insert(source.id, (selected, record.handle()));
            }
            #[cfg(target_os = "macos")]
            if require_continuity && state.releases_codex_server(id, record) {
                native_releases.push(record.handle());
            }
            chats.push(Chat {
                previous_sources: state
                    .upgrade_chats
                    .get(&source.id)
                    .cloned()
                    .unwrap_or_default(),
                source,
                launch,
            });
        }
        (
            (*state.proof).clone(),
            terminals,
            carried,
            chats,
            paired_codex,
        )
    };
    // The agent in each carried terminal, for the conversations this update
    // restarts. A terminal refuses the question once its input is cut.
    let restarts = !terminals.is_empty()
        || chats
            .iter()
            .any(|chat| !chat.source.native_continuity.retains_provider());
    let mut agents = Vec::with_capacity(carried.len());
    // Exclusive control fences raw client input; it does not stop the PTY
    // parser generating reply frames from later child output. Stop each
    // carried reader losslessly before ACK, then retain the exact reversible
    // cut through commit and emergency preservation. Future output remains
    // unread in the original kernel PTY until its exact successor adopts it.
    let mut prepared_input = Vec::with_capacity(carried.len());
    for terminal in &carried {
        let handle = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state.descriptor(0, terminal.source.id)?.session != terminal.source {
                return Err(upgrade_error(
                    "A carried terminal changed before its input could be verified",
                ));
            }
            state.terminals[&terminal.source.id].handle.clone()
        };
        agents.push(restarts.then(|| handle.observe_agent_process()).flatten());
        // Input still reaching a terminal's program, or a reply to a query it
        // just made, settles in moments or once it reads. The terminal resumed
        // and every earlier cut rolls back as `prepared_input` drops, so busy
        // asks the update to try again if input arrived since the review.
        prepared_input
            .push(PreparedTerminalInput::prepare(handle).map_err(terminal_preparation_refusal)?);
    }
    let store = discover().map_err(upgrade_error)?;
    unresolved_checkpoint(&store, &proof).map_err(upgrade_error)?;
    store
        .preflight_recovered(&mut chats)
        .map_err(upgrade_error)?;
    let mut frozen = Vec::with_capacity(terminals.len());
    let mut saved = Vec::with_capacity(terminals.len());
    // Every terminal that would refuse the upgrade is reported at once, so the
    // user resolves them in one pass instead of discovering them one retry at
    // a time. Snapshots taken before a blocker is found stay reversible under
    // the control gate, exactly as they do for any other refusal below.
    let mut blockers = Vec::new();
    for (
        mut source,
        handle,
        mut options,
        previous_sources,
        mut relaunches,
        execution_environment,
    ) in terminals
    {
        let snapshot = handle
            .prepare_upgrade()
            .map_err(terminal_preparation_refusal)?;
        let paired = paired_codex.get(&source.id).map(|(selected, native)| {
            let chat = chats
                .iter()
                .find(|chat| chat.source.id == source.id)
                .expect("paired chat collected with source");
            PairedCodex {
                selected,
                native,
                chat,
            }
        });
        let Some((checkpointed, recipe)) = terminal_checkpoint(
            &source,
            &handle,
            &snapshot,
            || handle.observe_agent_process(),
            paired,
            execution_environment.as_ref(),
            &mut relaunches,
            relaunch_agents,
        )?
        else {
            blockers.push(describe_upgrade_blocker(&source));
            continue;
        };
        source = checkpointed;
        if !relaunches.iter().any(|accepted| accepted.source == source) {
            tracing::info!(
                terminal = %source.id,
                program = %recipe.program,
                cwd = %recipe.working_directory.display(),
                active = snapshot.active,
                recovery = crate::upgrade::recovery_plan(&source)
                    .map_or("none", |(_, kind)| kind.label()),
                "upgrade checkpoints a terminal"
            );
        }
        apply_size(
            &mut options,
            snapshot.size,
            snapshot.theme,
            snapshot.minimum_contrast,
        );
        options.initially_visible = false;
        saved.push(Terminal {
            source,
            previous_sources,
            relaunches,
            recipe,
            options,
        });
        frozen.push(snapshot);
    }
    if !blockers.is_empty() {
        return Err(upgrade_error(upgrade_blockers_message(
            &blockers,
            relaunch_agents,
        )));
    }
    let mut checkpoint = Checkpoint::new(proof, saved, carried, chats);
    checkpoint.preserve_carried = require_continuity;
    checkpoint.saved_at_ms = Some(store.next_saved_at_ms());
    refuse_agents_launched_into_restarted_conversations(&checkpoint, &agents)?;
    let counts = (
        (checkpoint.terminals.len() + checkpoint.carried.len()) as u64,
        checkpoint.chats.len() as u64,
    );
    #[cfg(target_os = "macos")]
    for handle in &native_releases {
        handle.verify_update_release().map_err(upgrade_error)?;
    }
    // Previously exited chats are absent from the checkpoint. Make their
    // already-returnable receipts durable while a refusal can still keep
    // this daemon and its open archive files in control.
    let archive = host.exited_queue_archive();
    archive.preserve_on_exit().map_err(|error| {
        upgrade_error(format!(
            "Could not preserve queued chat input: {error}; update was not committed"
        ))
    })?;
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    state
        .validate_upgrade_capability(&capability, Instant::now())
        .map_err(upgrade_error)?;
    confirm_ended_providers(&state).map_err(upgrade_error)?;
    let continuing = if require_continuity {
        checkpoint
            .carried
            .iter()
            .map(|terminal| {
                state.terminals.get(&terminal.source.id)
                .filter(|record| record.handle.holder_identity().is_some())
                .map(|record| record.handle.clone())
                .ok_or_else(|| upgrade_error(format!(
                    "Terminal {} has no registered persistent owner; update was not committed",
                    terminal.source.id
                )))
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        Vec::new()
    };
    // Failure leaves control enabled and drops reversible pidfd freeze guards.
    store.save(&checkpoint).map_err(upgrade_error)?;
    #[cfg(target_os = "macos")]
    for handle in native_releases {
        handle.commit_update_release();
    }
    state.upgrade = Some(PreparedUpgrade {
        store,
        checkpoint,
        frozen,
        relaunch_agents,
        holders: holders.map(std::path::Path::to_owned),
        continuing,
        prepared_input,
    });
    // The capability is the person's word on the review it came from.
    if let Some(unfinished) = state.services.unfinished() {
        unfinished.exit_confirmed();
    }
    state.begin_shutdown();
    state.stay_away();
    state.shutdown_capabilities.clear();
    Ok(counts)
}

/// An agent typed into a shell pane keeps naming the conversation it was
/// launched into after leaving it, and only its process shows that: the pane's
/// launch is the shell. The restore can't tell it from a second writer, and
/// would stop once this daemon is gone. `agents` holds the one seen in each of
/// `checkpoint.carried`, in its order.
///
/// A standalone Codex conversation counts on macOS too. Its restore skips
/// [`crate::upgrade::ensure_no_surviving_process`], but what it reads instead
/// takes any Codex process whose arguments name the conversation for its
/// writer.
fn refuse_agents_launched_into_restarted_conversations(
    checkpoint: &crate::upgrade::handoff::Checkpoint,
    agents: &[Option<crate::model::agent_recovery::AgentProcess>],
) -> Result<(), ProtocolError> {
    let restarted = checkpoint.restarted_conversations();
    if restarted.is_empty() {
        return Ok(());
    }
    for (terminal, agent) in checkpoint.carried.iter().zip(agents) {
        let Some(agent) = agent else {
            continue;
        };
        if restarted.iter().any(|&(pane, provider, conversation)| {
            pane != terminal.source.id
                && provider == agent.provider
                && agent.launched_into(conversation)
        }) {
            return Err(upgrade_error(format!(
                "{} in {} (terminal {}) was started on a conversation that is now open elsewhere, where the update has to restart it. The update was not carried out. Quit that agent or close the other conversation, then update again.",
                agent.provider.label(),
                agent.launch.working_directory.display(),
                terminal.source.id
            )));
        }
    }
    Ok(())
}

/// A Codex conversation checkpointed from its own terminal, which the update
/// ends and restarts on the conversation's confirmed thread.
pub(in crate::host) struct PairedCodex<'a> {
    /// The Codex process the conversation was confirmed against.
    pub selected: &'a crate::model::agent_recovery::AgentProcess,
    pub native: &'a crate::chat::runtime::Handle,
    pub chat: &'a crate::upgrade::handoff::Chat,
}

/// How the update restarts a terminal it ends, from what `view` found in it:
/// the descriptor the successor restores and the launch that restarts it, or
/// `None` when restarting would lose an active job. Preparing decides this on
/// the terminal's stopped processes; an update's review predicts it on
/// running ones, so the two refuse the same terminals. `current` observes the
/// agent in the terminal's foreground, which only a paired Codex terminal
/// needs.
#[allow(clippy::too_many_arguments)]
pub(in crate::host) fn terminal_checkpoint(
    source: &TerminalSession,
    handle: &TerminalHandle,
    view: &impl crate::terminal::UpgradeView,
    current: impl FnOnce() -> Option<crate::model::agent_recovery::AgentProcess>,
    paired: Option<PairedCodex<'_>>,
    execution: Option<&crate::terminal_ipc::ChatExecutionEnvironment>,
    relaunches: &mut Vec<crate::terminal_ipc::UpgradeRelaunch>,
    relaunch_agents: bool,
) -> Result<Option<(TerminalSession, crate::model::LaunchRecipe)>, ProtocolError> {
    let (source, recipe) = if let Some(PairedCodex {
        selected,
        native,
        chat,
    }) = paired
    {
        // Only the still-confirmed attachment can supply execution for
        // the exact terminal descriptor already issued to its chat pane.
        let current = current()
            .ok_or_else(|| upgrade_error("The paired Codex source disappeared before upgrade"))?;
        if native.is_completed() || !native.owns_work() {
            return Err(upgrade_error(
                "The paired Codex source lost its native attachment",
            ));
        }
        // Restarting the agent alone would end whatever else its terminal
        // runs, which nothing authorized.
        if !view.only_agent_tree(current.pid) {
            tracing::info!(
                terminal = %source.id,
                "upgrade blocked by jobs a paired Codex terminal runs beside its agent"
            );
            return Ok(None);
        }
        let recipe = super::super::chat::paired_upgrade_recipe(
            selected,
            &current,
            &chat.launch,
            native.confirmed_session_id().as_deref(),
        )
        .map_err(upgrade_error)?;
        let source = super::super::chat::restored_terminal_source(
            chat.source.terminal.as_ref().expect("validated pair"),
            source,
        )
        .map_err(upgrade_error)?;
        (source, recipe)
    } else {
        let mut source = source.clone();
        source.resume_hint = view.hint().map(str::to_owned);
        let Some(recipe) = upgrade_recipe(&source, handle, view, relaunches, relaunch_agents)
            .map_err(upgrade_error)?
        else {
            return Ok(None);
        };
        (source, recipe)
    };
    if let Some(execution) = execution {
        validate_terminal_upgrade_environment(&recipe, execution)?;
    }
    Ok(Some((source, recipe)))
}

/// The launch that restarts a frozen terminal in the next daemon, or `None`
/// when that would lose an active job: a shell recipe alone cannot authorize
/// losing an arbitrary running job, so only an agent's own relaunch, accepted
/// by policy, stands in for one.
pub(super) fn upgrade_recipe(
    source: &TerminalSession,
    handle: &TerminalHandle,
    snapshot: &impl crate::terminal::UpgradeView,
    relaunches: &mut Vec<crate::terminal_ipc::UpgradeRelaunch>,
    relaunch_agents: bool,
) -> Result<Option<crate::model::LaunchRecipe>, String> {
    let exact = source
        .resume_hint
        .as_deref()
        .and_then(crate::model::agent_recovery::recipe_from_hint);
    if snapshot.active() && exact.is_none() {
        let accepted = relaunch_agents
            .then(|| handle.observe_agent_process())
            .flatten()
            .filter(|agent| snapshot.only_agent_tree(agent.pid))
            .and_then(|agent| upgrade_relaunch(&agent));
        let Some((recipe, kind)) = accepted else {
            tracing::info!(
                terminal = %source.id,
                program = %source.launch.program,
                relaunch_agents,
                "upgrade blocked by an active job without agent identity"
            );
            return Ok(None);
        };
        tracing::info!(
            terminal = %source.id,
            program = %recipe.program,
            cwd = %recipe.working_directory.display(),
            relaunch = kind,
            "upgrade relaunches an agent without exact conversation identity"
        );
        relaunches.push(crate::terminal_ipc::UpgradeRelaunch {
            source: source.clone(),
            recipe,
        });
    }
    crate::upgrade::checkpoint_recipe(source, relaunches).map(Some)
}

/// Refuses an update after a chat's worker failed to prove that its provider
/// stopped. Handing over would fail on it, but only once this daemon can no
/// longer go on, with its terminals ending for it.
pub(super) fn confirm_ended_providers(state: &HostState) -> Result<(), String> {
    state.services.chat_workers().confirmed().map_err(|error| {
        tracing::warn!(%error, "an update cannot hand over this daemon's chats");
        "A chat's agent could not be confirmed stopped, so no update can hand its conversation over. Nothing was changed. The update can install once the background service has stopped, which ends its running terminals".into()
    })
}

/// Refuses `store` holding a checkpoint an earlier update left unresolved,
/// which preparing would overwrite: another daemon's, or one past Prepared.
pub(in crate::host) fn unresolved_checkpoint(
    store: &crate::upgrade::handoff::Store,
    proof: &HostSessionProof,
) -> Result<(), String> {
    match store.load()? {
        Some(previous)
            if previous.proof != *proof
                || previous.phase != crate::upgrade::handoff::Phase::Prepared =>
        {
            Err(format!(
                "An unresolved upgrade checkpoint exists at {}; it will not be overwritten",
                store.path.display()
            ))
        }
        _ => Ok(()),
    }
}

/// Refuses an update that keeps its terminals running when their holders
/// have no private directory to wait in for the next daemon.
pub(in crate::host) fn preservation_directory_refusal() -> Result<(), String> {
    let holders = holder_directory()?;
    crate::secure_file::prepare_private_directory(&holders).map_err(|error| {
        format!("Cannot prepare terminal preservation: {error}; update was not committed")
    })
}

/// Where carried terminals' holders wait for the next daemon: this daemon's
/// private runtime directory, which the next one shares.
pub(super) fn holder_directory() -> Result<std::path::PathBuf, String> {
    crate::terminal::holder::directory()
}

pub(super) fn holder_socket(holders: &std::path::Path, terminal: TerminalId) -> std::path::PathBuf {
    crate::terminal::holder::socket(holders, terminal)
}

/// Whether replaying `checkpoint` must fail because a terminal it carried is
/// gone. Restore finds that out only after it has restarted conversations. Ask
/// this only of a checkpoint from an earlier boot: within its own, a holder
/// that doesn't answer can still be running.
///
/// Such a terminal can only be adopted from a holder that runs now. Restore
/// goes on without one where it may start the terminal again, keeps an
/// interrupted worktree setup for review, and lets a retained agent reopen its
/// console.
pub(in crate::host) fn loses_carried_terminal(
    checkpoint: &crate::upgrade::handoff::Checkpoint,
) -> bool {
    use crate::daemon::holder_registry::{self as registry, Kind};

    if !checkpoint.preserve_carried {
        return false;
    }
    let holders = holder_directory().ok();
    let held = |id| {
        holders.as_deref().is_some_and(|holders| {
            let socket = holder_socket(holders, id);
            match registry::recovery_candidate(&socket, Kind::Terminal) {
                Ok(Some(_)) => true,
                Ok(None) => registry::connect(&socket).is_ok(),
                // Adoption refuses such a record, too.
                Err(_) => false,
            }
        })
    };
    checkpoint.carried.iter().any(|terminal| {
        let id = terminal.source.id;
        !crate::upgrade::is_worktree_setup_recipe(&terminal.source.launch)
            && !checkpoint.chats.iter().any(|chat| {
                chat.source.id == id && chat.source.native_continuity.is_supported_retained_actor()
            })
            && !held(id)
    })
}

#[cfg(test)]
pub(in crate::host) fn finish_upgrade(host: &SharedHost) -> Result<(), String> {
    finish_upgrade_until(host, Instant::now() + crate::host::CHAT_JOIN_WAIT)
}

/// Provider close must succeed before Ready can authorize another writer.
pub(in crate::host) fn finish_upgrade_until(
    host: &SharedHost,
    deadline: Instant,
) -> Result<(), String> {
    let Some(PreparedUpgrade {
        store,
        mut checkpoint,
        mut frozen,
        relaunch_agents,
        holders,
        continuing,
        prepared_input,
    }) = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .upgrade
        .take()
    else {
        return Ok(());
    };
    let workers = host.services().chat_workers();
    workers.seal();
    let require_continuity = checkpoint.preserve_carried;
    let result = (|| {
        // Completed workers have already cached their final screen in their holder.
        // They are not relaunched from the checkpoint, but remain discoverable even
        // if another checkpoint component prevents this replacement from starting.
        let restarting = checkpoint
            .terminals
            .iter()
            .map(|terminal| terminal.source.id)
            .collect::<BTreeSet<_>>();
        let completed = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .terminals
            .values()
            .filter(|record| {
                record.handle.is_completed() && !restarting.contains(&record.session.id)
            })
            .map(|record| record.handle.clone())
            .collect::<Vec<_>>();
        for handle in completed {
            handle.preserve_completed_for_restart();
        }
        for terminal in &mut frozen {
            terminal.stop()?;
        }
        let chats = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            checkpoint
                .chats
                .iter()
                .map(|chat| {
                    state
                        .chats
                        .get(&chat.source.id)
                        .map(|record| (record.handle(), record.execution_instance()))
                        .ok_or_else(|| {
                            "Checkpoint native provider disappeared during shutdown".to_string()
                        })
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        for (chat, (handle, instance)) in checkpoint.chats.iter_mut().zip(chats) {
            let durable = handle.native_continuity().retains_provider();
            if durable {
                handle.preserve_for_restart()?;
            } else {
                handle.close()?;
            }
            if handle.owns_work() {
                return Err(
                    "Native provider shutdown remains unconfirmed; checkpoint retained".into(),
                );
            }
            super::super::agent_execution::flush_observations(host, chat.source.id, instance)?;
            if durable {
                // The retained server and every issued alias refer to this exact
                // launch. A terminal resume recipe describes a new server, not
                // the live owner the successor must authenticate. Preservation
                // stops the proxy publishing, so this reads the last identity
                // it accepted. Preparation refreshed the checkpoint's from the
                // helper, so a mismatch is a conversation confirmed since then,
                // or one that helper could not report within its budget.
                if chat.launch.session_id != handle.confirmed_session_id() {
                    return Err("Retained provider changed its confirmed conversation during upgrade; checkpoint retained".into());
                }
            } else {
                chat.launch.session_id = handle.confirmed_session_id();
                chat.launch.recipe = chat.launch.terminal_recipe().ok_or(
                "Closed provider did not retain its exact conversation identity; checkpoint retained",
            )?;
            }
        }
        // Saved readers and ended providers are absent from the checkpoint.
        // Their workers can still be paging or publishing a final update.
        // Stop these before waiting for every local join, including those
        // whose last handle was dropped outside the inventory.
        let included: BTreeSet<_> = checkpoint.chats.iter().map(|chat| chat.source.id).collect();
        let others = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            state
                .chats
                .iter()
                .filter(|(id, _)| !included.contains(*id))
                .map(|(_, record)| record.handle())
                .filter(|handle| !handle.is_remote())
                .collect::<Vec<_>>()
        };
        for handle in others {
            if handle.native_continuity().retains_provider() {
                handle.preserve_for_restart()?;
            } else {
                handle.close()?;
            }
        }
        workers.wait_until(deadline)?;
        // Carried last: a holder left waiting by an upgrade that then fails
        // outlives its daemon for nothing, and only the final save follows this.
        if let Some(holders) = &holders {
            let mut stopping = Vec::new();
            carry_terminals(
                host,
                &mut checkpoint,
                &mut stopping,
                relaunch_agents,
                holders,
                require_continuity,
            )?;
            for terminal in &mut stopping {
                terminal.stop()?;
            }
        }
        let handles = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .terminals
            .values()
            .map(|record| record.handle.clone())
            .collect::<Vec<_>>();
        for handle in handles {
            if let Err(error) = handle.shutdown()
                && !handle.is_completed()
            {
                return Err(error.to_string());
            }
        }
        checkpoint.phase = crate::upgrade::handoff::Phase::Ready;
        store.save(&checkpoint)
    })();
    if result.is_err() {
        // The outer shutdown tail still calls shutdown() on every handle.
        // Transfer these exact registered owners before returning the failure,
        // including errors before carrying or after the final save. Prepared
        // checkpoint evidence remains on disk for explicit recovery.
        for handle in continuing {
            if let Err(error) = handle.preserve_for_restart() {
                tracing::error!(%error, "could not preserve a confirmed continuing terminal after failed update");
            }
        }
    }
    // Keep every successful cut alive through the complete error-preserve
    // loop above. A transferred worker only acknowledges settlement; dropping
    // this guard can never resurrect it or reopen its input.
    drop(prepared_input);
    result
}

/// Leaves each carried terminal to its holder, to wait for the next daemon.
///
/// The upgrade is past refusing by now, so a terminal that cannot be carried
/// is checkpointed as prepare would have: frozen with the relaunched terminals
/// and restarted by the next daemon, unless that would lose an active job, in
/// which case it ends with this daemon like any terminal did before carrying.
pub(super) fn carry_terminals(
    host: &SharedHost,
    checkpoint: &mut crate::upgrade::handoff::Checkpoint,
    frozen: &mut Vec<crate::terminal::UpgradeSnapshot>,
    relaunch_agents: bool,
    holders: &std::path::Path,
    require_continuity: bool,
) -> Result<(), String> {
    if checkpoint.carried.is_empty() {
        return Ok(());
    }
    let prepared = crate::secure_file::prepare_private_directory(holders)
        .map_err(|error| format!("prepare {}: {error}", holders.display()));
    let mut carried = Vec::with_capacity(checkpoint.carried.len());
    let prepared_hints = checkpoint
        .carried
        .iter()
        .map(|terminal| (terminal.source.id, terminal.source.resume_hint.clone()))
        .collect::<BTreeMap<_, _>>();
    for mut terminal in std::mem::take(&mut checkpoint.carried) {
        let id = terminal.source.id;
        let Some(handle) = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .terminals
            .get(&id)
            .map(|record| record.handle.clone())
        else {
            if require_continuity {
                return Err(format!(
                    "Terminal {id} disappeared during confirmed update; checkpoint retained, no restart authorized"
                ));
            }
            tracing::warn!(terminal = %id, "a terminal to carry ended before the upgrade");
            continue;
        };
        let error = match prepared
            .clone()
            .and_then(|()| handle.carry(holder_socket(holders, id)))
        {
            Ok(state) => {
                tracing::info!(terminal = %id, "upgrade carries a terminal to the next daemon");
                apply_size(
                    &mut terminal.options,
                    state.size,
                    state.theme,
                    state.minimum_contrast,
                );
                terminal.source.resume_hint = state.hint;
                carried.push(terminal);
                continue;
            }
            Err(error) => error,
        };
        if require_continuity {
            return Err(format!(
                "Could not carry terminal {id}: {error}. Its exact registered owner and prepared checkpoint were retained; no replacement was launched"
            ));
        }
        // Completion can race the carry, or VT serialization can fail while
        // its process still runs. A registered holder can keep either result
        // without converting ownership into permission to execute a recipe.
        if crate::daemon::holder_registry::recovery_candidate(
            &holder_socket(holders, id),
            crate::daemon::holder_registry::Kind::Terminal,
        )
        .ok()
        .flatten()
        .is_some_and(|record| {
            handle.holder_identity() == Some(&record) && record.holder.is_current()
        }) && handle.preserve_for_restart().is_ok()
        {
            tracing::warn!(terminal = %id, %error,
                "upgrade preserves the registered holder without a new parser snapshot");
            carried.push(terminal);
            continue;
        }
        let paired = checkpoint.chats.iter().find(|chat| {
            chat.source.id == id
                && chat.launch.provider == crate::agent::Provider::Codex
                && chat.source.terminal.is_some()
        });
        let fallback = handle
            .prepare_upgrade()
            .map_err(|error| error.to_string())
            .and_then(|snapshot| {
                let mut source = terminal.source.clone();
                source.resume_hint.clone_from(&snapshot.hint);
                let mut relaunches = terminal.relaunches.clone();
                let recipe = upgrade_recipe(
                    &source,
                    &handle,
                    &snapshot,
                    &mut relaunches,
                    relaunch_agents,
                )?;
                Ok(recipe.map(|recipe| {
                    // The view of a chat runs without its permission options.
                    // As in `paired_upgrade_recipe`, the checkpoint names the
                    // launch as recorded, with the descriptor the chat holds.
                    let recorded = paired
                        .filter(|chat| chat.launch.resumes_in_terminal(&recipe))
                        .and_then(|chat| chat.launch.terminal_recipe());
                    match recorded {
                        Some(recorded) => {
                            source.resume_hint.clone_from(&terminal.source.resume_hint);
                            (source, relaunches, recorded, snapshot)
                        }
                        None => (source, relaunches, recipe, snapshot),
                    }
                }))
            });
        match fallback {
            Ok(Some((source, relaunches, recipe, snapshot))) => {
                tracing::warn!(terminal = %id, %error, program = %recipe.program,
                    "upgrade could not carry a terminal; the next daemon restarts it");
                let mut options = terminal.options;
                apply_size(
                    &mut options,
                    snapshot.size,
                    snapshot.theme,
                    snapshot.minimum_contrast,
                );
                checkpoint
                    .terminals
                    .push(crate::upgrade::handoff::Terminal {
                        source,
                        previous_sources: terminal.previous_sources,
                        relaunches,
                        recipe,
                        options,
                    });
                frozen.push(snapshot);
            }
            Ok(None) => tracing::warn!(terminal = %id, %error,
                "upgrade could not carry a terminal whose active job a restart would lose; it ends with this daemon"),
            Err(unrestartable) => tracing::warn!(terminal = %id, %error, %unrestartable,
                "upgrade could neither carry nor safely restart a terminal; it ends with this daemon"),
        }
    }
    checkpoint.carried = carried;
    // An agent can have moved to another conversation since prepare; one that
    // another writer claims would make the checkpoint unsaveable, and so
    // strand every carried terminal. Its restart then relies on what prepare saw.
    if let Err(error) = checkpoint.validate() {
        tracing::warn!(%error, "keeping the conversations prepare observed for carried terminals");
        for terminal in &mut checkpoint.carried {
            terminal.source.resume_hint = prepared_hints[&terminal.source.id].clone();
        }
    }
    Ok(())
}

pub(super) fn apply_size(
    options: &mut TerminalSpawnOptions,
    size: crate::terminal::TerminalSize,
    theme: crate::terminal::TerminalTheme,
    minimum_contrast: crate::terminal::TerminalMinimumContrast,
) {
    options.columns = size.columns;
    options.rows = size.rows;
    options.cell_width_px = size.cell_width_px;
    options.cell_height_px = size.cell_height_px;
    options.theme = theme;
    options.minimum_contrast = minimum_contrast;
}

/// Runs while HostLease is held, before accepting clients on the public listener.
/// Acknowledged updates defer checkpoint retirement until Ready proof is durable.
pub(in crate::host) fn restore_upgrade_with_digest(
    host: &SharedHost,
    processes: &std::path::Path,
    expected_digest: Option<&str>,
) -> Result<RestoredUpgrade, String> {
    let store = crate::upgrade::handoff::Store::discover()?;
    let checkpoint = store.load_for_restore_with_digest(expected_digest)?;
    let mut restored = restore_upgrade_checkpoint(
        host,
        store,
        checkpoint,
        processes,
        holder_directory().ok().as_deref(),
        expected_digest.is_none(),
    )?;
    if expected_digest.is_none() {
        restored.finish(host)?;
    }
    Ok(restored)
}

#[cfg(test)]
pub(in crate::host) fn restore_upgrade(host: &SharedHost) -> Result<Vec<TerminalId>, String> {
    Ok(restore_upgrade_with_digest(host, std::path::Path::new("/proc"), None)?.unattached)
}

/// Lifecycle fixtures inspect real kernel data for their owned process roster
/// and prove provider retirement without unrelated protected host processes.
#[cfg(all(test, target_os = "linux"))]
pub(in crate::host) fn restore_upgrade_with_process_fixture(
    host: &SharedHost,
    processes: &std::path::Path,
) -> Result<Vec<TerminalId>, String> {
    Ok(restore_upgrade_with_digest(host, processes, None)?.unattached)
}

/// An acknowledged incomplete update authorizes attaching its original holder
/// only. In particular, missing holders never fall back to a launch recipe.
pub(in crate::host) fn adopt_prepared_terminal(
    host: &SharedHost,
    terminal: &crate::upgrade::handoff::Carried,
) -> bool {
    adopt_carried_terminal(
        host,
        terminal,
        holder_directory().ok().as_deref(),
        std::path::Path::new("/proc"),
        false,
    )
}

/// A holder's private record is discovery only. The live holder must return
/// matching process evidence and the previous daemon's issued lineage before
/// its PTY may be attached; a matching numeric terminal ID alone is insufficient.
/// Called only after the terminal holder authenticated these descriptors and
/// the restored worker was installed. A console keeps Chat authority until its
/// native holder installs the exact paired successor.
pub(super) fn restore_terminal_execution_authority(
    host: &SharedHost,
    source: &TerminalSession,
    previous: &[TerminalSession],
) -> Result<(), String> {
    use crate::agent_execution::HostedSession;
    // Without the shared model the daemon hosts the terminal and nothing can
    // dispatch to it. Its agent stays on the previous descriptor, so a later
    // prompt is refused, as for a relaunch whose authority could not move.
    let Ok(registry) = super::super::agent_execution::registry(host) else {
        #[cfg(target_os = "linux")]
        {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state.workspace_reopening
                && let Some(record) = state.terminals.get(&source.id)
            {
                let worker = record.handle.clone();
                state.workspace_deferred_terminals.insert(
                    source.id,
                    DeferredTerminalAuthority {
                        worker,
                        source: source.clone(),
                        previous: previous.to_vec(),
                    },
                );
            }
        }
        return Ok(());
    };
    let authority = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .retained_agent_authority_source(source.id)?;
    let Some(HostedSession::Terminal(stored)) = authority else {
        return Ok(());
    };
    let successor = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .descriptor(0, source.id)
        .map_err(|error| error.message)?
        .session;
    if successor.continuity.live_proof().is_none() {
        // An adopted terminal that finished draining before authority restore
        // ran has no live process left to adopt into a successor proof, so
        // never overwrite `agent_authorities` with proofless
        // `RelaunchAvailable`. Still verify the stored authority belongs to
        // this holder's authenticated lineage.
        if previous
            .iter()
            .chain(std::iter::once(source))
            .any(|known| super::super::model::same_authenticated_terminal(known, &stored))
        {
            return Ok(());
        }
        return Err("The issuing capability belongs to another session lineage".into());
    }
    let retained: Vec<HostedSession> = previous
        .iter()
        .chain(std::iter::once(source))
        .cloned()
        .map(HostedSession::Terminal)
        .collect();
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .adopt_carried_terminal(&retained, successor)?;
    Ok(())
}

/// [`restore_terminal_execution_authority`] for a terminal whose adoption its
/// holder confirmed. Its process and screen are this daemon's whatever becomes
/// of its agent, so a refusal is that agent's problem alone, as it is for a
/// relaunched conversation: the agent keeps its previous descriptor and
/// refuses new prompts. The holder keeps the terminal's lineage, so the next
/// daemon to adopt it tries again.
fn restore_adopted_authority(
    host: &SharedHost,
    source: &TerminalSession,
    previous: &[TerminalSession],
) {
    if let Err(error) = restore_terminal_execution_authority(host, source, previous) {
        tracing::warn!(terminal = %source.id, %error,
            "adopted a terminal, but its agent could not be moved to this daemon; the agent keeps its previous descriptor and refuses new prompts");
    }
}

#[cfg(target_os = "linux")]
pub(in crate::host) fn reconcile_reopened_terminal_authority(
    host: &SharedHost,
) -> Result<(), String> {
    let (gate, publications) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let publications = state
            .publication_pending
            .iter()
            .filter(|(_, pending)| pending.deferred_workspace)
            .filter_map(|(&id, pending)| {
                let record = state.terminals.get(&id)?;
                Some((id, pending.handle.clone(), record.options.clone()))
            })
            .collect::<Vec<_>>();
        if state.is_shutting_down()
            || (state.workspace_deferred_terminals.is_empty() && publications.is_empty())
        {
            return Ok(());
        }
        (Arc::clone(&state.control_gate), publications)
    };
    let Some(_admission) = gate.try_shared() else {
        return Err("Control admission is busy while reopening terminal authority".into());
    };
    let mut failure = None;
    for (id, worker, options) in publications {
        if let Err(error) = publish_installed_terminal(host, None, id, &worker, &options) {
            match error.code {
                ProtocolErrorCode::TerminalNotFound => (),
                ProtocolErrorCode::ViewConflict => {
                    // This saved binding was removed or superseded. Retrying
                    // its old generation would block current pane edits.
                    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                    if state.publication_pending.get(&id).is_some_and(|pending| {
                        pending.deferred_workspace && pending.handle.same_worker(&worker)
                    }) {
                        state.publication_pending.remove(&id);
                    }
                    tracing::warn!(%id, "the carried terminal's previous workspace binding changed before publication");
                }
                _ => {
                    failure.get_or_insert(error.message);
                }
            }
        }
    }
    let pending = std::mem::take(
        &mut host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .workspace_deferred_terminals,
    );
    for (id, authority) in pending {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.is_shutting_down() || crate::daemon::termination_requested() {
            break;
        }
        let current = state.terminals.get(&id).is_some_and(|record| {
            record.handle.same_worker(&authority.worker) && !record.handle.is_completed()
        });
        drop(state);
        if current
            && let Err(error) =
                restore_terminal_execution_authority(host, &authority.source, &authority.previous)
        {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            state.workspace_deferred_terminals.insert(id, authority);
            failure.get_or_insert(error);
        }
    }
    failure.map_or(Ok(()), Err)
}

/// An agent row names the exact descriptor its provider was issued, and
/// dispatch refuses any other. A relaunched provider has a new descriptor under
/// the same ID, so move the agent, its console and its delegated authority to
/// it. Only the previous daemons' checkpointed sources are lineage. The agent
/// recorded one either as issued or after its provider confirmed the
/// conversation, and before any console was paired with it: a console is
/// recorded beside the agent's session, not in it.
///
/// A refusal leaves the agent on its previous descriptor, so its next prompt is
/// refused rather than delivered to an unproved process. It does not fail the
/// restore: the conversation itself was relaunched and confirmed, and windows
/// still resolve it through the upgrade aliases.
pub(super) fn restore_relaunched_execution_authority(
    host: &SharedHost,
    recovered: Option<&crate::upgrade::handoff::RecoveredChats>,
    id: TerminalId,
) {
    let (registry, successor, mut sources) = {
        let Some(registry) = host.services().execution_registry() else {
            return;
        };
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let (Some(record), Some(sources)) = (state.chats.get(&id), state.upgrade_chats.get(&id))
        else {
            return;
        };
        (registry, record.session(), sources.clone())
    };
    let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let adopted = (|| {
        if let Some(recovered) = recovered {
            use crate::agent_execution::HostedSession;
            let mut saved = registry.retained_agent_sources(id)?;
            if !saved.is_empty()
                && let Some(pane) = registry.chat_pane_descriptor(id)?
            {
                saved.push(HostedSession::Chat(pane));
            }
            for saved in saved {
                if let HostedSession::Chat(source) = saved {
                    sources.extend(recovered.sources_for_agent(&source, &successor)?);
                }
            }
        }
        adopt_relaunched_agent(&mut registry, &sources, successor)
    })();
    if let Err(reason) = adopted {
        tracing::warn!(session = %id, %reason,
            "relaunched conversation was restored, but its agent could not be moved to the new provider; the agent keeps its previous descriptor and refuses new prompts");
    }
}

pub(super) fn adopt_relaunched_agent(
    registry: &mut super::super::model::Registry,
    sources: &[crate::upgrade::handoff::ChatSource],
    successor: crate::chat::Session,
) -> Result<bool, String> {
    use crate::agent_execution::HostedSession;
    let mut retained = Vec::new();
    for saved in sources {
        let mut confirmed = saved.source.clone();
        confirmed.launch.session_id = saved.launch.session_id.clone();
        for issued in [saved.source.clone(), confirmed] {
            if issued.terminal.is_some() {
                let mut unpaired = issued.clone();
                unpaired.terminal = None;
                retained.push(HostedSession::Chat(unpaired));
            }
            retained.push(HostedSession::Chat(issued));
        }
    }
    // This daemon issued the fresh capability before a paired terminal had
    // been restored or a new Claude helper had committed installation.
    if let Some(HostedSession::Chat(started)) =
        registry.retained_agent_authority_source(successor.id)?
        && started.proof == successor.proof
        && (started.native_continuity == successor.native_continuity
            || (started.native_continuity == crate::chat::NativeContinuity::ReconnectOnly
                && successor.native_continuity.is_supported_retained_actor()))
        && (crate::chat::Session {
            terminal: successor.terminal.clone(),
            native_continuity: successor.native_continuity.clone(),
            ..started.clone()
        }) == successor
    {
        retained.push(HostedSession::Chat(started));
    }
    registry.adopt_authenticated_agent_session(&retained, &HostedSession::Chat(successor))
}

pub(in crate::host) fn restore_orphaned_holders(host: &SharedHost) -> Result<(), String> {
    restore_orphaned_holders_preserving(host, &Default::default())
}

/// A settled recovery can pause a console's chat while keeping its terminal.
/// Those historical IDs remain eligible only for fresh holder authentication;
/// the ordinary orphan route below never falls back to executing a recipe.
pub(in crate::host) fn restore_orphaned_holders_preserving(
    host: &SharedHost,
    preserved: &std::collections::BTreeSet<TerminalId>,
) -> Result<(), String> {
    use crate::{daemon::holder_registry::Kind, host::taking_up::Left};

    let directory = crate::terminal::holder::directory()?;
    let proof = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .clone();
    let mut records = crate::daemon::holder_registry::recovery_candidates(
        &directory,
        &proof.boot_id,
        Kind::Terminal,
    )?;
    let stopped = crate::upgrade::floor::load()?;
    {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        records.retain(|record| {
            if state.terminals.contains_key(&record.terminal) {
                return false;
            }
            let blocked = stopped.blocks_terminal(record.terminal)
                && !preserved.contains(&record.terminal);
            if blocked {
                host.lifecycle().taking_up().note_adoption(record.terminal, None, Step::RestoreTerminal, Problem::StoppedForUpdate);
                tracing::warn!(name: "stopped_terminal_holder_left", terminal = %record.terminal, "an update stopped this terminal, so its holder is not taken up in this pass");
            }
            !blocked
        });
    }
    // A holder answers within its own deadline or is left as it is, and
    // neither its silence nor its refusal concerns another terminal.
    let taking_up = host.lifecycle().taking_up();
    taking_up.expect(records.len());
    side_by_side::each(&records, |record| {
        if crate::daemon::termination_requested() {
            taking_up.interrupt();
        } else {
            adopt_orphaned_holder(host, &directory, &proof, record, || Some(()));
        }
        taking_up.settled(host, Kind::Terminal, record.terminal, Left::Returning);
    });
    Ok(())
}

/// How long one holder may take to say what it holds.
const INSPECTION: Duration = Duration::from_secs(5);

/// Adopts the terminal of one holder that an earlier daemon left. A failure
/// is this terminal's alone: it is held when its worker was already installed,
/// and otherwise its holder keeps it for a later attempt. Once the holder has
/// answered, nothing is changed unless `admit` lets it, for as long as what it
/// returns is kept.
pub(in crate::host) fn adopt_orphaned_holder<A>(
    host: &SharedHost,
    directory: &std::path::Path,
    proof: &crate::model::HostSessionProof,
    record: &crate::daemon::holder_registry::Record,
    admit: impl FnOnce() -> Option<A>,
) {
    let socket = crate::terminal::holder::socket(directory, record.terminal);
    let taking_up = host.lifecycle().taking_up();
    // What the adopted worker inherits, until it is recorded on it.
    let mut unrecorded = None;
    let restored = (|| {
        let (recovery, screen_lost) =
            taking_up.inspect_helper(record.kind, record.terminal, INSPECTION, |answer_by| {
                crate::terminal::inspect_holder_until(&socket, record, proof, answer_by)
            })?;
        let Some(_admitted) = admit() else {
            return Ok(());
        };
        let mut session = recovery.source.clone();
        session.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: session.launch.clone(),
            last_exit: None,
        };
        unrecorded = Some((recovery.clone(), screen_lost));
        taking_up.note_adoption(
            record.terminal,
            None,
            Step::RestoreTerminal,
            Problem::NotFinished,
        );
        start_terminal_view(
            host,
            0,
            session,
            recovery.options.clone(),
            recovery.execution_environment.clone(),
            false,
            Some(socket.clone()),
            Some(recovery),
        )
        .inspect_err(|error| {
            taking_up.terminal_failed(record.terminal, Step::RestoreTerminal, error)
        })
        .map_err(|error| error.message)?;
        let (recovery, screen_lost) = unrecorded.take().expect("inherited before starting");
        host.lock()
            .unwrap_or_else(|p| p.into_inner())
            .record_adopted_original(
                &recovery,
                screen_lost,
                recovery.source.resume_hint.as_deref(),
            )
            .inspect_err(|error| {
                taking_up.terminal_failed(record.terminal, Step::RecordTerminal, error)
            })
            .map_err(|error| error.message)?;
        restore_adopted_authority(host, &recovery.source, &recovery.previous_sources);
        Ok::<_, String>(())
    })();
    let Err(error) = restored else {
        return;
    };
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    if state.terminals.contains_key(&record.terminal) {
        // A failed source publication returns before the inheritance
        // is recorded. Record it on the worker this attempt installed,
        // live or already completed, so it keeps the lineage and
        // recovery facts of an original whose later restoration
        // failed. Recording it also releases client 0.
        let inherited = unrecorded.take().map(|(recovery, screen_lost)| {
            state.record_adopted_original(
                &recovery,
                screen_lost,
                recovery.source.resume_hint.as_deref(),
            )
        });
        // Adoption may already have committed and activated the
        // reader before its publication or lineage failed. Hold that
        // exact owner alone and forbid automatic execution; this
        // does not claim its already-active prefix is still unparsed.
        // Nothing about it affects the other originals. One that
        // has exited keeps its custody too, and startup would wait
        // for that without a hold.
        let mut message = format!(
            "Orphan terminal {} retained its original owner after restore failed: {error}",
            record.terminal
        );
        // Restoration starts the view attached. With nothing left to
        // record, release client 0 directly. If the worker refuses the
        // visibility change, detach keeps client 0 attached.
        let released = inherited.unwrap_or_else(|| state.detach(0, record.terminal));
        if let Err(detach) = released {
            tracing::warn!(terminal = %record.terminal, error = %detach.message, "failed orphan restore could not release its client 0 attachment");
            message.push_str(&format!(
                "; restoration could not release its attachment: {}",
                detach.message
            ));
        }
        state.hold_original(record.terminal, message);
        tracing::warn!(terminal = %record.terminal, %error, "orphan adoption retained original ownership; the terminal is held until it is closed");
        return;
    }
    drop(state);
    tracing::warn!(terminal = %record.terminal, %error, "could not adopt orphaned terminal; preserved its holder");
}

/// Sentinel restore failure for an operator-requested stop; see
/// [`restore_upgrade_from`].
const RESTORE_TERMINATED: &str = "daemon termination was requested during upgrade restore";

/// The one path that restores a checkpointed chat. Each chat takes exactly
/// one: a second attempt on a retained conversation finds the actor the first
/// attempt reattached and refuses it, failing the whole restore.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ChatRestore {
    /// A managed Codex CLI, whose thread server must exist before its TUI.
    CodexListener,
    /// A provider that outlived the previous daemon. It is reattached, and a
    /// refusal is that conversation's problem alone; it is never relaunched.
    Retained,
    /// Relaunched from its checkpointed launch once carried terminals return.
    Relaunch,
}

impl ChatRestore {
    fn of(chat: &crate::upgrade::handoff::Chat) -> Self {
        if chat.source.native_continuity.retains_provider() {
            Self::Retained
        } else if super::super::chat::owns_codex_listener(&chat.source) {
            Self::CodexListener
        } else {
            Self::Relaunch
        }
    }
}

/// Leave a proved-stopped conversation without a saved pane for its next
/// prompt. Run this only after Ready and the former writer have been checked.
pub(super) fn defer_idle_upgrade_restart(
    host: &SharedHost,
    saved: &crate::upgrade::handoff::Chat,
    candidate_authors: &BTreeSet<String>,
) -> Result<bool, String> {
    use crate::agent_execution::{HostedSession, Lineage};
    use crate::upgrade::handoff::{ChatSource, issued_chat_source_matches};

    let id = saved.source.id;
    if saved.source.terminal.is_some() {
        return Ok(false);
    }
    let Ok(registry) = super::super::agent_execution::registry(host) else {
        return Ok(false);
    };
    let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
    let agent = store.agent_for_session(id)?;
    let source = match &agent {
        Some(agent) if !agent.closed && agent.console.is_none() => match &agent.session {
            Some(HostedSession::Chat(bound))
                if bound.launch.session_id.is_some()
                    && bound.launch.session_id == saved.launch.session_id =>
            {
                bound
            }
            _ => return Ok(false),
        },
        None if saved.launch.session_id.is_some() => &saved.source,
        _ => return Ok(false),
    };
    let lineage = store.session_lineage(id)?.unwrap_or(Lineage(id));
    if candidate_authors.contains(&lineage.to_string())
        || !store.chat_placement(id)?.panes.is_empty()
        || (agent.is_none() && store.lineage_agent(lineage)?.is_some())
    {
        return Ok(false);
    }
    let issued = ChatSource {
        source: saved.source.clone(),
        launch: saved.launch.clone(),
    };
    if !issued_chat_source_matches(&issued, source)
        || super::super::chat::capacity::owes_nothing(
            &store,
            id,
            &store.pending_message_lineages_including_exact()?,
        ) != Ok(agent.as_ref().map(|agent| agent.id))
        || super::super::chat::has_native_owner(source).map_err(|error| error.message)?
    {
        return Ok(false);
    }
    if agent.is_some() {
        // Keep the agent and its conversation address so a prompt can reopen
        // the exact saved source even if another daemon takes over.
        store.stop_agent_process(
            &HostedSession::Chat(source.clone()),
            super::super::agent_execution::now(),
        )?;
    }
    Ok(true)
}

/// Restarts one conversation the previous daemon stopped for the update.
///
/// Its provider was stopped before the checkpoint became Ready, so a restart
/// that fails is that conversation's problem alone, as a refused reattachment
/// is for a retained one: what this restart started is positively stopped, the
/// conversation is recorded for its pane to reopen, and the rest of the update
/// is restored. Only a stop that cannot be proved, or a daemon asked to stop,
/// fails the whole restore, since then something of it may still run.
pub(super) fn restart_or_stop(
    host: &SharedHost,
    chat: &crate::upgrade::handoff::Chat,
    queue_budget: &crate::chat::runtime::UpgradeRestoreQueueBudget,
    candidate_authors: Option<&BTreeSet<String>>,
) -> Result<Option<crate::upgrade::handoff::UnattachedChat>, String> {
    match candidate_authors.map(|authors| defer_idle_upgrade_restart(host, chat, authors)) {
        Some(Ok(true)) => {
            tracing::info!(session = %chat.source.id, "left a stopped provider for its next prompt");
            return Ok(None);
        }
        None | Some(Ok(false)) => {}
        Some(Err(error)) => {
            tracing::warn!(session = %chat.source.id, %error, "could not defer an idle provider restart");
        }
    }
    // A debug fixture's stand-in for a restart that fails: nothing starts,
    // and the conversation is stopped and recorded as a failed one is.
    #[cfg(debug_assertions)]
    let injected = super::super::fixture_startup_recovery::stopped().map(str::to_owned);
    #[cfg(not(debug_assertions))]
    let injected: Option<String> = None;
    let restarted = match injected {
        Some(reason) => Err(reason),
        None => super::super::chat::restore_upgrade_with_queue_budget(host, chat, queue_budget),
    };
    let Err(reason) = restarted else {
        return Ok(None);
    };
    if crate::daemon::termination_requested() {
        return Err(RESTORE_TERMINATED.to_owned());
    }
    super::super::chat::stop_failed_upgrade_restore(host, chat, false).map_err(|stop| {
        format!("{reason}; stopping that restart could not be confirmed: {stop}")
    })?;
    tracing::warn!(session = %chat.source.id, %reason,
        "a conversation the update stopped could not be restarted; its restart was stopped, nothing was resent, and the rest of the update was restored");
    Ok(Some(crate::upgrade::handoff::UnattachedChat::stopped(
        chat.clone(),
        reason,
    )))
}

#[cfg(test)]
pub(super) fn restore_upgrade_from(
    host: &SharedHost,
    store: crate::upgrade::handoff::Store,
    proc_root: &std::path::Path,
    holders: Option<&std::path::Path>,
) -> Result<Vec<TerminalId>, String> {
    let checkpoint = store.load_for_restore_with_digest(None)?;
    let mut restored =
        restore_upgrade_checkpoint(host, store, checkpoint, proc_root, holders, true)?;
    restored.finish(host)?;
    Ok(restored.unattached)
}

#[derive(Default)]
pub(in crate::host) struct RestoredUpgrade {
    /// Startup must avoid immediately retrying these native conversations.
    pub(in crate::host) unattached: Vec<TerminalId>,
    finalization: Option<RestoreFinalization>,
}

pub(super) struct RestoreFinalization {
    store: Arc<crate::upgrade::handoff::Store>,
    interrupted_setups: bool,
    lost_terminals: bool,
    #[cfg(target_os = "macos")]
    restoring_digest: Option<String>,
}

impl RestoredUpgrade {
    #[cfg(target_os = "macos")]
    pub(in crate::host) fn claimed_checkpoint(&self) -> bool {
        self.finalization.is_some()
    }

    #[cfg(target_os = "macos")]
    pub(in crate::host) fn checkpoint_digest_for_removal(&self) -> Option<&str> {
        self.finalization
            .as_ref()
            .filter(|finalization| !finalization.interrupted_setups && !finalization.lost_terminals)
            .and_then(|finalization| finalization.restoring_digest.as_deref())
    }

    #[cfg(target_os = "macos")]
    pub(in crate::host) fn finish_archived_locked(&mut self, state: &mut HostState) {
        self.finalization.take();
        state.retained_startup_checkpoint.take();
    }

    pub(in crate::host) fn finish(&mut self, host: &SharedHost) -> Result<(), String> {
        self.finish_locked(&mut host.lock().unwrap_or_else(|p| p.into_inner()))
    }

    pub(in crate::host) fn finish_locked(&mut self, state: &mut HostState) -> Result<(), String> {
        let Some(finalization) = self.finalization.take() else {
            return Ok(());
        };
        let store = &finalization.store;
        let result = if finalization.lost_terminals {
            // This archive also serves an interrupted setup of the same update.
            store.archive_lost_terminal().map(|evidence| {
                tracing::warn!(evidence = %evidence.display(),
                    "A terminal was lost in the update; its checkpoint was preserved and other sessions were restored");
            })
        } else if finalization.interrupted_setups {
            store.archive_interrupted_setup().map(|evidence| {
                tracing::warn!(evidence = %evidence.display(),
                    "Interrupted worktree setup requires explicit review; its checkpoint was preserved and other sessions were restored");
            })
        } else {
            store.remove()
        };
        if let Err(error) = result {
            let message = format!(
                "Upgrade restore finalization failed while retaining its original owners: {error}"
            );
            state.retain_startup_recovery(message.clone());
            return Err(message);
        }
        state.retained_startup_checkpoint.take();
        Ok(())
    }
}

#[cfg(target_os = "macos")]
pub(super) struct ParkedUpdate {
    pub(super) expected: BTreeSet<TerminalId>,
    pub(super) promotions: BTreeMap<TerminalId, crate::terminal::ParkedTerminalPromotion>,
}

#[cfg(target_os = "macos")]
impl HostState {
    pub(in crate::host) fn has_parked_update(&self) -> bool {
        self.parked_update.is_some()
    }

    pub(super) fn parks_update_terminal(&self, id: TerminalId) -> bool {
        self.parked_update
            .as_ref()
            .is_some_and(|update| update.expected.contains(&id))
    }

    pub(in crate::host) fn parked_update_inventory(
        &self,
    ) -> Result<Vec<TerminalDescriptor>, String> {
        let update = self
            .parked_update
            .as_ref()
            .ok_or("No carried terminal update is staged")?;
        if self.terminals.len() != update.expected.len()
            || update.promotions.len() != update.expected.len()
            || !self.chats.is_empty()
        {
            return Err("The staged update did not hold exactly the reviewed terminals".into());
        }
        update
            .expected
            .iter()
            .map(|id| {
                let record = self
                    .terminals
                    .get(id)
                    .ok_or_else(|| format!("Terminal {id} was not parked"))?;
                if !record.handle.is_parked_for_update()
                    || !record
                        .handle
                        .holder_identity()
                        .is_some_and(|holder| holder.holder.is_current())
                {
                    return Err(format!(
                        "Terminal {id} no longer has its original live holder"
                    ));
                }
                self.descriptor_with_lineage(0, *id)
                    .map_err(|error| error.message)
            })
            .collect()
    }

    pub(in crate::host) fn grant_parked_update(&mut self) -> Result<(), String> {
        let update = self
            .parked_update
            .as_mut()
            .ok_or("No carried terminal update is staged")?;
        for (id, promotion) in &mut update.promotions {
            promotion
                .grant()
                .map_err(|error| format!("Terminal {id}: {error}"))?;
        }
        Ok(())
    }

    pub(in crate::host) fn parked_update_promotions_confirmed(&mut self) -> Result<bool, String> {
        let update = self
            .parked_update
            .as_mut()
            .ok_or("No carried terminal update is staged")?;
        let mut settled = Vec::new();
        for (id, promotion) in &update.promotions {
            if promotion
                .outcome()
                .map_err(|error| format!("Terminal {id}: {error}"))?
                .is_some()
            {
                settled.push(*id);
            }
        }
        for id in settled {
            update.promotions.remove(&id);
        }
        let empty = update.promotions.is_empty();
        self.sync_parked_update_lifecycle();
        Ok(empty)
    }

    pub(in crate::host) fn parked_terminal_results(
        &self,
    ) -> Result<Option<BTreeSet<TerminalId>>, String> {
        let update = self
            .parked_update
            .as_ref()
            .ok_or("No carried terminal update is staged")?;
        let mut completed = BTreeSet::new();
        for id in &update.expected {
            let record = self
                .terminals
                .get(id)
                .ok_or_else(|| format!("Terminal {id} disappeared after promotion"))?;
            if !record
                .handle
                .holder_identity()
                .is_some_and(|holder| holder.holder.is_current())
            {
                return Err(format!("Terminal {id} lost its original holder"));
            }
            if record.handle.startup_unresolved() {
                return Err(format!("Terminal {id} did not confirm promotion"));
            }
            if record.handle.is_completed() {
                if !record.handle.retained_original_result() {
                    return Err(format!(
                        "Terminal {id} could not confirm its original final screen"
                    ));
                }
                completed.insert(*id);
            } else if record.handle.original_root_exited().map_err(|error| {
                format!("Terminal {id} could not verify its original root: {error}")
            })? {
                return Ok(None);
            }
        }
        Ok(Some(completed))
    }

    pub(in crate::host) fn retained_terminal_results(&self) -> BTreeSet<TerminalId> {
        self.terminals
            .iter()
            .filter_map(|(id, record)| record.handle.retained_original_result().then_some(*id))
            .collect()
    }

    pub(in crate::host) fn end_parked_update(&mut self) {
        self.parked_update.take();
        self.sync_parked_update_lifecycle();
    }
}

/// Park the acknowledged holders under the inherited runtime lease. The
/// checkpoint stays Ready on disk until the selected daemon finishes.
#[cfg(target_os = "macos")]
pub(in crate::host) fn stage_installed_carried_terminals(
    host: &SharedHost,
    store: crate::upgrade::handoff::Store,
    checkpoint: &crate::upgrade::handoff::Checkpoint,
) -> Result<Option<RestoredUpgrade>, String> {
    use crate::daemon::holder_registry::{self as registry, Kind};
    let holders = holder_directory()?;
    let expected = checkpoint
        .carried
        .iter()
        .map(|terminal| terminal.source.id)
        .collect();
    let records = registry::observe_update_roster(Kind::Terminal, &checkpoint.proof.boot_id)
        .map_err(|error| error.to_string())?;
    let actual = records
        .iter()
        .map(|record| record.terminal)
        .collect::<BTreeSet<_>>();
    let proof = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .clone();
    if expected != actual || !parked_native_roster_matches(checkpoint, &proof)? {
        return Ok(None);
    }
    for record in records {
        let socket = registry::socket(&holders, record.terminal);
        if !crate::terminal::holder_protects_replay(&socket, &record, &proof)? {
            return Ok(None);
        }
    }
    if crate::daemon::termination_requested() {
        return Err(RESTORE_TERMINATED.to_owned());
    }
    let store = Arc::new(store);
    {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        state.enable_holder_recovery();
        state.set_parked_update(ParkedUpdate {
            expected,
            promotions: BTreeMap::new(),
        });
        state.retained_startup_checkpoint = Some(checkpoint.clone());
        state.upgrade_evidence.replace(Some(store.clone()));
    }
    for terminal in &checkpoint.carried {
        if crate::daemon::termination_requested() {
            return Err(RESTORE_TERMINATED.to_owned());
        }
        if !adopt_carried_terminal(
            host,
            terminal,
            Some(&holders),
            std::path::Path::new("/proc"),
            false,
        ) {
            return Err(format!(
                "The original holder for terminal {} could not be parked",
                terminal.source.id
            ));
        }
        // Nothing is promoted yet, so one original that did not park cleanly
        // still stops the whole update.
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(error) = state
            .startup_recovery()
            .or_else(|| state.original_hold(terminal.source.id))
        {
            return Err(error.to_owned());
        }
    }
    Ok(Some(RestoredUpgrade {
        unattached: Vec::new(),
        finalization: Some(RestoreFinalization {
            store,
            interrupted_setups: false,
            lost_terminals: false,
            restoring_digest: None,
        }),
    }))
}

#[cfg(target_os = "macos")]
pub(in crate::host) fn parked_native_roster_matches(
    checkpoint: &crate::upgrade::handoff::Checkpoint,
    proof: &HostSessionProof,
) -> Result<bool, String> {
    use crate::daemon::holder_registry::{self as registry, Kind};
    let native = registry::observe_update_roster(Kind::Native, &checkpoint.proof.boot_id)
        .map_err(|error| error.to_string())?;
    if native.len() != checkpoint.chats.len() {
        return Ok(false);
    }
    for record in native {
        let Some(chat) = checkpoint
            .chats
            .iter()
            .find(|chat| chat.source.id == record.terminal)
        else {
            return Ok(false);
        };
        let (held, exited) = crate::chat::native_holder::inspect_sources(
            &record,
            proof,
            std::slice::from_ref(&chat.source),
        )?;
        if exited
            || held.confirmed_thread != chat.source.launch.session_id
            || !held
                .server_process
                .as_ref()
                .is_some_and(|server| server.is_current())
            || !held.recognizes(&chat.source)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Once the selected successor acknowledges every original terminal, publish
/// its model sources and move durable execution authority to those owners.
#[cfg(target_os = "macos")]
pub(in crate::host) fn finish_installed_carried_terminals(host: &SharedHost) -> Result<(), String> {
    let publications = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let update = state
            .parked_update
            .as_ref()
            .ok_or("No carried terminal update is staged")?;
        update
            .expected
            .iter()
            .map(|id| {
                let record = state
                    .terminals
                    .get(id)
                    .ok_or_else(|| format!("Terminal {id} disappeared after promotion"))?;
                if (record.handle.is_completed() && !record.handle.retained_original_result())
                    || record.handle.startup_unresolved()
                    || !record
                        .handle
                        .holder_identity()
                        .is_some_and(|holder| holder.holder.is_current())
                {
                    return Err(format!(
                        "Terminal {id} did not prove live original custody after promotion"
                    ));
                }
                let (source, previous) = record
                    .upgrade_sources
                    .split_last()
                    .ok_or_else(|| format!("Terminal {id} has no original lineage"))?;
                Ok((
                    *id,
                    record.handle.clone(),
                    record.options.clone(),
                    source.clone(),
                    previous.to_vec(),
                ))
            })
            .collect::<Result<Vec<_>, String>>()?
    };
    for (id, handle, options, source, previous) in publications {
        // Every original is promoted, so one that cannot be published is held
        // alone, as when an ordinary restore adopts it.
        if let Err(error) = publish_installed_terminal(host, None, id, &handle, &options) {
            tracing::warn!(terminal = %id, error = %error.message,
                "promoted a carried terminal whose source publication failed; it is held until it is closed");
            host.lock()
                .unwrap_or_else(|p| p.into_inner())
                .hold_original(
                    id,
                    format!("Terminal {id} adoption retained its original owner but its source publication failed: {}", error.message),
                );
            continue;
        }
        if handle
            .holder_identity()
            .is_some_and(|record| record.root.is_current())
        {
            restore_adopted_authority(host, &source, &previous);
        }
    }
    Ok(())
}

/// Stop starting checkpointed processes as soon as termination is requested.
/// On graceful abort `close_failed_restore` closes replacements already started
/// and returns the checkpoint to Ready. Hard interruption leaves Restoring
/// evidence, which never authorizes automatic replay of native sessions.
pub(super) fn restore_upgrade_checkpoint(
    host: &SharedHost,
    store: crate::upgrade::handoff::Store,
    checkpoint: Option<(crate::upgrade::handoff::Checkpoint, String)>,
    proc_root: &std::path::Path,
    holders: Option<&std::path::Path>,
    allow_idle_deferral: bool,
) -> Result<RestoredUpgrade, String> {
    use crate::upgrade::{
        ensure_no_surviving_process,
        handoff::{Phase, UnattachedChat},
    };
    let store = Arc::new(store);
    host.set_upgrade_evidence(None);
    forget_departed_unattached(&store);
    // Reattachment and close retire unattached evidence only once published
    // here. A chat reattached mid-restore is retired with the restore's own
    // record instead, so a failed restore never loses an earlier entry.
    let publish = || {
        host.set_upgrade_evidence(Some(store.clone()));
    };
    let Some((mut checkpoint, saved_digest)) = checkpoint else {
        publish();
        return Ok(RestoredUpgrade::default());
    };
    if checkpoint
        .chats
        .iter()
        .any(|chat| ChatRestore::of(chat) != ChatRestore::Retained)
    {
        checkpoint.require_ready().map_err(|error| format!(
            "{error}. Evidence: {}. After inspecting the exact provider conversations and stopping any agent still running in them, `{} daemon abandon-upgrade --yes` archives this checkpoint, so that the daemon starts without reopening its chats; opening a chat continues it. If the command finds agents still running in chats, it names them and changes nothing",
            store.path.display(),
            crate::upgrade::this_command()
        ))?;
    }
    for terminal in &checkpoint.terminals {
        ensure_no_surviving_process(&terminal.source, std::process::id(), proc_root)?;
    }
    for chat in &checkpoint.chats {
        let disposition = ChatRestore::of(chat);
        // A private holder authenticates the exact still-running server. Its
        // presence is the purpose of adoption, not permission to relaunch it.
        if disposition == ChatRestore::Retained {
            continue;
        }
        // A standalone owned Codex listener has no terminal lineage. Use the
        // confirmed checkpoint thread, pinned writers and account writer lock.
        // The actual launch rechecks them under its allocation reservation.
        #[cfg(target_os = "macos")]
        if disposition == ChatRestore::CodexListener
            && chat.source.terminal.is_none()
            && proc_root == std::path::Path::new("/proc")
        {
            let source = crate::upgrade::handoff::restored_chat(&chat.source, &chat.launch)?;
            let boot = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .proof()
                .boot_id
                .clone();
            super::super::chat::require_ended_codex_execution(host, &source, &boot)
                .map_err(|error| error.to_string())?;
            continue;
        }
        let terminal = TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: chat.source.id,
            launch: chat
                .launch
                .terminal_recipe()
                .ok_or("Native exact recipe unavailable")?,
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::DetachedSameBoot {
                host_session_id: checkpoint.proof.host_session_id.clone(),
                boot_id: checkpoint.proof.boot_id.clone(),
                host_incarnation: checkpoint.proof.host_incarnation.clone(),
            },
        };
        ensure_no_surviving_process(&terminal, std::process::id(), proc_root)?;
    }
    if crate::daemon::termination_requested() {
        tracing::warn!(
            checkpoint = %store.path.display(),
            "skipped upgrade restore because the daemon was asked to stop; the checkpoint remains replayable"
        );
        return Ok(RestoredUpgrade::default());
    }
    // Restoration records its progress on disk, but retained-owner admission
    // must still use the exact Ready payload accepted at this boundary.
    let ready_checkpoint = (checkpoint.phase == Phase::Ready).then(|| checkpoint.clone());
    // Finishing a console intent must never admit unfinished recipe replay.
    let can_resume_console = checkpoint.phase != Phase::Prepared && checkpoint.terminals.is_empty();
    let restoring_digest = store.transition_restore_phase(&saved_digest, Phase::Restoring)?;
    checkpoint.phase = Phase::Restoring;
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .retained_startup_checkpoint = Some(checkpoint.clone());
    let mut adopted = Vec::new();
    let mut unattached = Vec::new();
    let mut reattached = Vec::new();
    let mut interrupted_setups = false;
    let mut lost_terminals = false;
    // Codex restarts stay serial: a TUI needs its exact listener first, and
    // servers starting together would queue behind each other's startup lock.
    // Share lock queue time so one external lock holder cannot delay every
    // restart by another minute while this daemon cannot yet accept clients.
    let queue_budget = crate::chat::runtime::UpgradeRestoreQueueBudget::default();
    // Verified updates need the existing successor roster. Ordinary startup
    // can defer an unopened chat once it knows no candidate needs its author.
    let candidate_authors = if allow_idle_deferral
        && checkpoint
            .chats
            .iter()
            .any(|chat| ChatRestore::of(chat) != ChatRestore::Retained)
    {
        super::super::candidates::Handle::open()
            .and_then(|handle| handle.author_lineages())
            .inspect_err(|error| tracing::warn!(%error, "cannot verify candidate authors before deferring provider restarts"))
            .ok()
    } else {
        None
    };
    let started = std::time::Instant::now();
    let restored = (|| {
        // A managed CLI connects to its thread's server. Recreate that exact
        // actor first; starting the TUI first races a socket that does not exist.
        for chat in &checkpoint.chats {
            if ChatRestore::of(chat) == ChatRestore::CodexListener {
                unattached.extend(restart_or_stop(
                    host,
                    chat,
                    &queue_budget,
                    candidate_authors.as_ref(),
                )?);
            }
        }
        // Carried terminals are adopted before anything is relaunched: their
        // processes have been waiting unattended since the previous daemon left.
        for terminal in &checkpoint.carried {
            if crate::daemon::termination_requested() {
                return Err(RESTORE_TERMINATED.to_owned());
            }
            let continued = adopt_carried_terminal(
                host,
                terminal,
                holders,
                proc_root,
                !checkpoint.preserve_carried,
            );
            let recovery = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .startup_recovery()
                .map(str::to_owned);
            if let Some(error) = recovery {
                return Err(error);
            }
            if continued {
                adopted.push(terminal.source.id);
            } else if crate::upgrade::is_worktree_setup_recipe(&terminal.source.launch) {
                interrupted_setups = true;
                setup_restore::retain_pane(host, &terminal.source, &terminal.source.launch);
            } else if checkpoint.preserve_carried {
                let id = terminal.source.id;
                if carried_terminal_ended(host, &checkpoint.proof, id, holders) {
                    tracing::warn!(terminal = %id,
                        program = %terminal.source.launch.program,
                        working_directory = %terminal.source.launch.working_directory.display(),
                        "a terminal carried across the upgrade ended before it was adopted; nothing was run again and its pane reopens from its saved record");
                    lost_terminals = true;
                    continue;
                }
                let resumed = if can_resume_console {
                    restore_interrupted_console(
                        host,
                        ready_checkpoint.as_ref().unwrap_or(&checkpoint),
                        terminal,
                        holders,
                    )
                } else {
                    Ok(false)
                };
                match resumed {
                    Ok(true) => {
                        adopted.push(id);
                        reattached.push(id);
                        continue;
                    }
                    Ok(false) => {}
                    // Its agent is held, with its provider and accepted work
                    // left to their helper. No terminal survives to be found,
                    // so only that conversation is left to report below.
                    Err(error)
                        if host
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .held_agent(id)
                            .is_some() =>
                    {
                        tracing::warn!(terminal = %id, %error,
                            "an agent's console could not reconnect again; only that agent is held");
                        continue;
                    }
                    Err(error) => return Err(error),
                }
                return Err(format!(
                    "Terminal {id} could not be authenticated for continued ownership; no recipe restart was authorized. Its checkpoint was retained for explicit recovery. Once nothing of that terminal is still running, `cagents daemon stop` and then `cagents daemon abandon-upgrade --yes` archive the checkpoint, and the daemon starts without it"
                ));
            }
        }
        // Completed paired views are deliberately absent from the execution
        // checkpoint, but their authenticated holders retain the final screen.
        // Restore those receipts before requiring a native pair to match.
        if checkpoint.chats.iter().any(|chat| {
            chat.source.terminal.is_some() && chat.source.native_continuity.retains_provider()
        }) {
            restore_orphaned_holders(host)?;
        }
        // Each retained conversation has its own provider holder, which a
        // refused reattachment leaves untouched: nothing was started, relaunched
        // or resent for it. So one refusal, such as Codex no longer finding the
        // thread's rollout, is that conversation's problem to report, not a
        // reason to keep every other session and the daemon itself down.
        // The checkpoint names no conversation twice, so none waits for another.
        let retained: Vec<_> = checkpoint
            .chats
            .iter()
            .filter(|chat| {
                ChatRestore::of(chat) == ChatRestore::Retained
                    && !reattached.contains(&chat.source.id)
            })
            .collect();
        let refused = side_by_side::try_each(&retained, |chat| {
            if crate::daemon::termination_requested() {
                return Err(RESTORE_TERMINATED.to_owned());
            }
            let restore = if let Some(ready) = &ready_checkpoint {
                super::super::chat::restore_ready_checkpoint(host, &chat.source, ready).map(|_| ())
            } else {
                super::super::chat::restore_upgrade(host, chat)
            };
            let Err(reason) = restore else {
                return Ok(None);
            };
            if crate::daemon::termination_requested() {
                return Err(RESTORE_TERMINATED.to_owned());
            }
            tracing::warn!(session = %chat.source.id, %reason,
                "retained native conversation could not be reattached after the upgrade; its holder and checkpoint evidence were kept and nothing was restarted or resent");
            host.lock()
                .unwrap_or_else(|p| p.into_inner())
                .native_adoption_failures
                .remember_upgrade(chat, &reason);
            Ok(Some(UnattachedChat::new((*chat).clone(), reason)))
        })?;
        for (chat, refused) in retained.iter().zip(refused) {
            match refused {
                Some(refused) => unattached.push(refused),
                None => reattached.push(chat.source.id),
            }
        }
        for terminal in &checkpoint.terminals {
            if crate::daemon::termination_requested() {
                return Err(RESTORE_TERMINATED.to_owned());
            }
            if crate::upgrade::is_worktree_setup_recipe(&terminal.source.launch) {
                interrupted_setups = true;
                setup_restore::retain_pane(host, &terminal.source, &terminal.recipe);
                continue;
            }
            // An unattached conversation's paired view would reconnect to its
            // retained server as a new, unowned client. Keep it as evidence.
            if let Some(chat) = unattached
                .iter_mut()
                .find(|chat| chat.summary.id == terminal.source.id)
            {
                tracing::warn!(terminal = %terminal.source.id,
                    "not relaunching the paired view of an unattached native conversation; its checkpoint entry was kept as evidence");
                chat.terminal = Some(terminal.clone());
                continue;
            }
            let pair = checkpoint.chats.iter().find(|chat| {
                chat.launch.provider == crate::agent::Provider::Codex
                    && chat.source.id == terminal.source.id
                    && chat
                        .source
                        .terminal
                        .as_ref()
                        .is_some_and(|source| source.id == terminal.source.id)
            });
            let mut session = if let Some(chat) = pair {
                crate::upgrade::handoff::paired_terminal_source(chat, terminal)?
            } else {
                terminal.source.clone()
            };
            // The view's own command can hold the permission options it once
            // started with, and the thread may have changed mode in its chat
            // since. Reopened without them, it keeps the thread's own.
            let execution = pair
                .map(|chat| chat.launch.terminal_recipe_with_permission_mode(None))
                .transpose()?;
            if pair.is_none() {
                session.launch = terminal.recipe.clone();
            }
            session.continuity = TerminalContinuity::RelaunchAvailable {
                recipe: session.launch.clone(),
                last_exit: None,
            };
            let paired = {
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                state.chats.get_mut(&session.id).is_some_and(|record| {
                    if !super::super::chat::owns_codex_listener(&record.session()) {
                        return false;
                    }
                    record.set_returning_terminal(true);
                    true
                })
            };
            // One agent that may not start is its own trouble. Asked here, as
            // the start below would fail everybody's return.
            if !paired
                && let Err(error) = super::super::agent_execution::holds::admit_terminal(
                    host,
                    &session,
                    execution.as_ref().unwrap_or(&session.launch),
                )
            {
                tracing::warn!(terminal = %session.id, error = %error.message,
                    "not restarting an agent's terminal after the upgrade; its pane reopens from its saved record");
                lost_terminals = true;
                continue;
            }
            let previous = checkpoint_relaunch_history(
                host,
                &terminal.source,
                &terminal.previous_sources,
                &terminal.relaunches,
                &terminal.options,
            );
            let (descriptor, _) = start_terminal_view_owned(
                host,
                0,
                session,
                terminal.options.clone(),
                None,
                paired,
                None,
                previous,
                None,
                execution,
            )
            .map_err(|error| error.message)?;
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if paired && let Some(chat) = state.chats.get_mut(&terminal.source.id) {
                chat.set_returning_terminal(false);
                chat.set_terminal(Some(Box::new(descriptor.session)));
            }
            state
                .adopt_upgrade_lineage(
                    &terminal.source,
                    &terminal.previous_sources,
                    &terminal.relaunches,
                )
                .map_err(|error| error.message)?;
        }
        let restart = |chat: &&crate::upgrade::handoff::Chat| {
            if crate::daemon::termination_requested() {
                return Err(RESTORE_TERMINATED.to_owned());
            }
            restart_or_stop(host, chat, &queue_budget, candidate_authors.as_ref())
        };
        let (codex, others): (Vec<_>, Vec<_>) = checkpoint
            .chats
            .iter()
            .filter(|chat| ChatRestore::of(chat) == ChatRestore::Relaunch)
            .partition(|chat| chat.launch.provider == crate::agent::Provider::Codex);
        for chat in &codex {
            unattached.extend(restart(chat)?);
        }
        unattached.extend(
            side_by_side::try_each(&others, restart)?
                .into_iter()
                .flatten(),
        );
        let recovered = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            checkpoint
                .chats
                .iter()
                .filter_map(|chat| {
                    if unattached
                        .iter()
                        .any(|entry| entry.summary.id == chat.source.id)
                    {
                        return None;
                    }
                    let record = state.chats.get(&chat.source.id)?;
                    let mut replacement = record.session();
                    replacement.launch.session_id = record.handle().session_id();
                    replacement.native_continuity = record.handle().native_continuity();
                    Some(crate::upgrade::handoff::RecoveredChat {
                        evidence: chat.clone(),
                        replacement,
                        aliases: Vec::new(),
                    })
                })
                .collect::<Vec<_>>()
        };
        store.record_recovered(&recovered)?;
        // Until this is durable, the checkpoint is the only record of what
        // was left unattached, so it must be written before that is consumed.
        store.record_unattached(&unattached, &reattached)?;
        tracing::info!(
            conversations = checkpoint.chats.len(),
            unattached = unattached.len(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "restored the update's conversations"
        );
        Ok::<_, String>(())
    })();
    if let Err(mut error) = restored {
        let mut unproved_restart = false;
        // A retained helper started by this restore is provisional until the
        // checkpoint is accepted. On abort, release it without touching the
        // old agent binding or the original holders adopted above.
        for chat in &checkpoint.chats {
            if ChatRestore::of(chat) == ChatRestore::Retained {
                continue;
            }
            let id = chat.source.id;
            let provisional = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                state
                    .chats
                    .get(&id)
                    .is_some_and(|record| record.handle().actor_identity().is_some())
                    || state
                        .native_actor_startups
                        .get(&id)
                        .is_some_and(|startup| startup.local_source().is_none())
            };
            if provisional
                && let Err(stop) = super::super::chat::stop_failed_upgrade_restore(host, chat, true)
            {
                unproved_restart = true;
                error.push_str(&format!(
                    "; could not prove teardown of restarted chat {id}: {stop}"
                ));
            }
        }
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if unproved_restart
            || state
                .terminals
                .values()
                .any(|record| !record.handle.is_completed())
            || state
                .chats
                .values()
                .any(|record| record.handle().owns_work())
        {
            let message = format!(
                "Upgrade restore retained original ownership: {error}; checkpoint retained at {}",
                store.path.display()
            );
            state.upgrade_evidence.replace(Some(store.clone()));
            state.retain_startup_recovery(message.clone());
            return Err(message);
        }
        drop(state);
        // A synchronous failure can be retried only after positively closing
        // every newly started writer. A crash has no such proof and retains
        // Restoring, which is never automatically replayed for native sessions.
        let closed = close_failed_restore(host, &adopted, holders).is_ok();
        if closed {
            store.transition_restore_phase(&restoring_digest, Phase::Ready)?;
        }
        // Any failure observed while stopping is an abandoned replay, not a
        // broken one: report the stop and let the caller shut down promptly.
        if closed && crate::daemon::termination_requested() {
            tracing::warn!(
                checkpoint = %store.path.display(),
                %error,
                "abandoned upgrade restore because the daemon was asked to stop; the checkpoint remains replayable"
            );
            return Ok(RestoredUpgrade::default());
        }
        return Err(format!(
            "Upgrade restore failed: {error}; checkpoint retained at {}",
            store.path.display()
        ));
    }
    // Only now is every relaunched provider kept. Moving an agent earlier
    // would leave it on a descriptor that a failed restore then closes, which
    // a replay of this checkpoint could no longer recognize.
    let recovered = match store.recovered_chats() {
        Ok(recovered) => Some(recovered),
        Err(reason) => {
            tracing::warn!(%reason, "cannot read published lineage for agent adoption");
            None
        }
    };
    for chat in &checkpoint.chats {
        if ChatRestore::of(chat) != ChatRestore::Retained {
            restore_relaunched_execution_authority(host, recovered.as_ref(), chat.source.id);
        }
    }
    publish();
    if !unattached.is_empty() {
        tracing::warn!(
            conversations = unattached.len(),
            evidence = %store.unattached_path().display(),
            "the daemon upgrade finished, but native conversations it could not restore need attention"
        );
    }
    Ok(RestoredUpgrade {
        unattached: unattached.iter().map(|chat| chat.summary.id).collect(),
        finalization: Some(RestoreFinalization {
            store,
            interrupted_setups,
            lost_terminals,
            #[cfg(target_os = "macos")]
            restoring_digest: Some(restoring_digest),
        }),
    })
}

/// Forgets unattached conversations whose native holder no longer exists,
/// as after a reboot or once the holder itself exited: nothing in cagents can
/// reattach or close them any more, so they would otherwise warn forever.
/// Their identity stays in the log for manual recovery from provider storage.
/// A conversation whose restart was stopped never has a holder, so its notice
/// lasts until the next daemon start; its pane can reopen it at any time.
pub(super) fn forget_departed_unattached(store: &crate::upgrade::handoff::Store) {
    use crate::daemon::holder_registry::{self as registry, Kind};
    let conversations = match store.unattached() {
        Ok(conversations) if conversations.is_empty() => return,
        Ok(conversations) => conversations,
        Err(error) => {
            tracing::warn!(%error, "cannot read unattached-conversation evidence");
            return;
        }
    };
    let directory = match registry::directory(Kind::Native) {
        Ok(directory) => directory,
        Err(error) => {
            tracing::warn!(%error, "cannot inspect native holders for unattached conversations");
            return;
        }
    };
    let departed = conversations
        .iter()
        .filter(|conversation| {
            let gone = match registry::evidence(
                &registry::socket(&directory, conversation.id),
                Kind::Native,
            ) {
                Ok(None) => true,
                // A record outliving its holder process, as after that holder
                // was killed, leaves nothing to reattach or close either.
                Ok(Some(record)) => record.holder_gone(),
                Err(error) => {
                    tracing::warn!(session = %conversation.id, %error,
                        "kept unattached conversation whose holder evidence cannot be read");
                    false
                }
            };
            if gone {
                tracing::warn!(session = %conversation.id,
                    conversation = ?conversation.conversation,
                    working_directory = %conversation.working_directory.display(),
                    "the native holder of an unattached conversation is gone; reopen it from its provider's session storage if it is still wanted");
            }
            gone
        })
        .map(|conversation| conversation.id)
        .collect::<Vec<_>>();
    if let Err(error) = store.record_unattached(&[], &departed) {
        tracing::warn!(%error, "could not forget unattached conversations whose holders are gone");
    }
}

/// The update evidence this daemon restored from, or else whatever the
/// update that verifies it reads.
pub(super) fn deliberate_close_evidence(
    host: &SharedHost,
) -> Result<Option<Arc<crate::upgrade::handoff::Store>>, String> {
    match host.upgrade_evidence() {
        Some(store) => Ok(Some(store)),
        None => Ok(crate::upgrade::handoff::Store::existing()?.map(Arc::new)),
    }
}

/// A record that this daemon is closing or stopping the conversation `id` on
/// purpose, without anyone asking, so the update that handed it over accounts
/// for it rather than reporting it lost. Its recovered lineage is kept with
/// the record, since closing forgets it.
///
/// Take one just before the close or stop, and end it once that returns,
/// without the host lock held. The record then stands only if the
/// conversation is no longer listed. One the attempt left running is
/// withdrawn, so anything that later loses it is a loss. So is one whose stop
/// was still unconfirmed when the attempt returned: should it stop after
/// all, the update reports it missing rather than risk hiding a loss.
pub(in crate::host) struct DeliberateClose {
    host: SharedHost,
    id: TerminalId,
    recorded: bool,
}

impl DeliberateClose {
    /// Records the close, when an update handed this daemon the
    /// conversation. Failing to write that record, the caller leaves it
    /// running. Evidence that can't be read accounts for nothing either way,
    /// so it does not hold the close back.
    pub(in crate::host) fn record(
        host: &SharedHost,
        id: TerminalId,
        reason: crate::upgrade::handoff::CloseReason,
    ) -> Result<Self, String> {
        let store = match deliberate_close_evidence(host) {
            Ok(store) => store,
            Err(error) => {
                tracing::warn!(session = %id, %error, "update evidence is unreadable; closing without recording it");
                None
            }
        };
        let recorded = match store {
            Some(store) => store.record_retired(id, host.proof(), reason)?,
            None => false,
        };
        Ok(Self {
            host: host.clone(),
            id,
            recorded,
        })
    }

    /// Keeps the retired record in place when a remote stop attempt returned
    /// an unconfirmed error (for example a lost helper reply), so a stop that
    /// actually took effect is not reported as a lost conversation. The host's
    /// observation handler settles the record once the proxy publishes either
    /// a closed/unlisted state (keeping it) or a newer running state
    /// (withdrawing it) (#8051).
    pub(in crate::host) fn defer_until_settled(mut self) {
        if !self.recorded {
            return;
        }
        {
            let mut state = self.host.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(record) = state.chats.get(&self.id)
                && super::super::chat::lists_chat_record(&state, record)
            {
                let instance = record.execution_instance();
                let generation = record.handle().observe_next_update();
                state
                    .unconfirmed_deliberate_closes
                    .insert(self.id, (instance, generation));
                state
                    .chat_presentation
                    .set_has_unconfirmed_deliberate_closes(true);
            }
        }
        self.recorded = false;
    }
}

/// Withdraws any deliberate-close record for `id` (for example after an
/// unconfirmed stop is proved still running, or when a stopped/parked
/// conversation reopens) so a later unexpected loss is still reported (#8051).
pub(in crate::host) fn forget_deliberate_close(host: &SharedHost, id: TerminalId) {
    {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        state.unconfirmed_deliberate_closes.remove(&id);
        state
            .chat_presentation
            .set_has_unconfirmed_deliberate_closes(!state.unconfirmed_deliberate_closes.is_empty());
    }
    let withdrawn = deliberate_close_evidence(host)
        .and_then(|store| store.map_or(Ok(()), |store| store.forget_retired(id)));
    if let Err(error) = withdrawn {
        tracing::warn!(session = %id, %error, "could not withdraw the record of a conversation left open");
    }
}

/// Withdraws any deliberate-close record for a reopened conversation `id`, any
/// explicitly known predecessor IDs in `extra`, and any predecessors recorded
/// for `id` in the workspace model registry (#8051).
pub(in crate::host) fn forget_deliberate_close_for_reopened(
    host: &SharedHost,
    id: TerminalId,
    extra: impl IntoIterator<Item = TerminalId>,
) {
    let mut ids = vec![id];
    ids.extend(extra);
    let has_unconfirmed = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        for target in &ids {
            state.unconfirmed_deliberate_closes.remove(target);
        }
        let non_empty = !state.unconfirmed_deliberate_closes.is_empty();
        state
            .chat_presentation
            .set_has_unconfirmed_deliberate_closes(non_empty);
        non_empty
    };
    let store = match deliberate_close_evidence(host) {
        Ok(store) => store,
        Err(error) => {
            tracing::warn!(session = %id, %error, "could not read deliberate-close evidence on reopen");
            None
        }
    };
    if store.is_none() && !has_unconfirmed {
        return;
    }
    if let Ok(registry) = crate::host::workspace::writer(host)
        && let Ok(predecessors) = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session_predecessors(id)
    {
        ids.extend(predecessors);
    }
    if has_unconfirmed {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        for target in &ids {
            state.unconfirmed_deliberate_closes.remove(target);
        }
        state
            .chat_presentation
            .set_has_unconfirmed_deliberate_closes(!state.unconfirmed_deliberate_closes.is_empty());
    }
    if let Some(store) = store {
        for target in ids {
            if let Err(error) = store.forget_retired(target) {
                tracing::warn!(session = %target, %error, "could not withdraw deliberate-close record on reopen");
            }
        }
    }
}

impl Drop for DeliberateClose {
    fn drop(&mut self) {
        if !self.recorded {
            return;
        }
        // Listed as inventory will list it once the stop releases the fence
        // that lists it meanwhile.
        let running = {
            let state = self.host.lock().unwrap_or_else(|p| p.into_inner());
            state
                .chats
                .get(&self.id)
                .is_some_and(|record| super::super::chat::lists_chat_record(&state, record))
        };
        if !running {
            return;
        }
        forget_deliberate_close(&self.host, self.id);
    }
}

/// Explicit conversation closure ends the need to retain its issued pane aliases.
pub(in crate::host) fn retire_recovered_upgrade_chat(host: &SharedHost, id: TerminalId) {
    if let Some(store) = host.upgrade_evidence()
        && let Err(error) = store.retire_recovered(id)
    {
        tracing::warn!(session = %id, %error, "could not retire closed conversation recovery evidence");
    }
}

/// Retires the stopped-restart evidence of a conversation started again.
pub(in crate::host) fn retire_stopped_upgrade_chat(host: &SharedHost, id: TerminalId) {
    let Some(store) = host.upgrade_evidence() else {
        return;
    };
    if let Err(error) = store.retire_stopped_unattached(id) {
        tracing::warn!(session = %id, %error,
            "could not retire the evidence of a reopened conversation");
    }
}

/// Why the last update's restore stopped the conversation `source` names.
pub(in crate::host) fn stopped_upgrade_reason(
    host: &SharedHost,
    source: &crate::chat::Session,
) -> Option<String> {
    host.upgrade_evidence()?.stopped_reason(source)
}

/// Forgets that a retained native conversation was left unattached by an
/// upgrade, once it has been reattached or explicitly closed.
pub(in crate::host) fn retire_unattached_upgrade_chat(host: &SharedHost, id: TerminalId) {
    let Some(store) = host.upgrade_evidence() else {
        return;
    };
    if let Err(error) = store.retire_unattached(id) {
        tracing::warn!(session = %id, %error,
            "could not retire resolved unattached-conversation evidence");
    }
}

/// How many times a carried terminal's holder is asked for it before the
/// terminal is given up, and how long apart: a holder busy with another
/// connection answers the next one.
const ADOPTION_ATTEMPTS: u32 = 3;
const ADOPTION_RETRY: Duration = Duration::from_millis(500);
/// How long the processes of a carried terminal that could not be adopted may
/// take to end, once their holder hangs them up, before a restart is refused.
const ABANDONED_EXIT_GRACE: Duration = Duration::from_secs(2);

pub(super) fn restore_interrupted_console(
    host: &SharedHost,
    checkpoint: &crate::upgrade::handoff::Checkpoint,
    terminal: &crate::upgrade::handoff::Carried,
    holders: Option<&std::path::Path>,
) -> Result<bool, String> {
    use crate::daemon::holder_registry::{self as registry, Kind};

    let id = terminal.source.id;
    // The validated checkpoint has already matched this carried descriptor
    // to the chat's exact issued pair.
    let Some(chat) = checkpoint.chats.iter().find(|chat| {
        chat.source.id == id && chat.source.native_continuity.is_supported_retained_actor()
    }) else {
        return Ok(false);
    };
    let Some(holders) = holders else {
        return Ok(false);
    };
    if crate::agent_execution::console_agent(&terminal.source.launch).is_none()
        || registry::recovery_candidate(&holder_socket(holders, id), Kind::Terminal)?.is_some()
        || !super::super::agent_execution::registry(host)?
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .has_console_relaunch(id)?
    {
        return Ok(false);
    }

    // A prior restore may have released the old view and journaled the
    // replacement before stopping. Let the retained actor authenticate that
    // intent and publish its new pair through the regular console path.
    if checkpoint.phase == crate::upgrade::handoff::Phase::Ready {
        super::super::chat::restore_ready_checkpoint(host, &chat.source, checkpoint)?;
    } else {
        super::super::chat::restore_upgrade(host, chat)?;
    }
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    let paired = state
        .chats
        .get(&id)
        .and_then(|chat| chat.paired_terminal.as_ref());
    if !state.terminals.get(&id).is_some_and(|terminal| {
        !terminal.handle.is_completed()
            && terminal.handle.holder_identity().is_some()
            && paired.is_some_and(|paired| paired.same_worker(&terminal.handle))
    }) {
        return Err(format!(
            "The retained console {id} did not restore its live pair"
        ));
    }
    Ok(true)
}

/// Whether a carried terminal that could not be adopted has certainly ended:
/// the computer restarted since the checkpoint, or this boot's own record of
/// its holder names a holder and a program that are both gone. A record that is
/// missing or unreadable proves nothing, since the original may still run.
///
/// This never authorizes a launch. Reopening the pane checks again for anything
/// the terminal left running.
fn carried_terminal_ended(
    host: &SharedHost,
    saved_by: &HostSessionProof,
    id: TerminalId,
    holders: Option<&std::path::Path>,
) -> bool {
    let rebooted = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        saved_by.boot_id != state.proof().boot_id
    };
    rebooted
        || holders.is_some_and(|holders| {
            matches!(
                crate::terminal::holder::evidence(&holder_socket(holders, id)),
                Ok(Some(record)) if record.holder_gone() && record.root.is_gone()
            )
        })
}

/// Adopts a carried terminal from the holder its predecessor left it with,
/// reporting whether it did.
///
/// Its process has already outlived one daemon, so no failure here aborts the
/// rest of the restore: a terminal whose holder is gone is restarted from its
/// safe recipe once nothing of it survives, and otherwise left for the user,
/// since starting a second copy beside a surviving one could corrupt its work.
pub(super) fn adopt_carried_terminal(
    host: &SharedHost,
    terminal: &crate::upgrade::handoff::Carried,
    holders: Option<&std::path::Path>,
    proc_root: &std::path::Path,
    allow_restart: bool,
) -> bool {
    let id = terminal.source.id;
    #[cfg(target_os = "macos")]
    let parked = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .parks_update_terminal(id);
    #[cfg(not(target_os = "macos"))]
    let parked = false;
    let mut error = "no directory for holders".to_owned();
    let taking_up = host.lifecycle().taking_up();
    taking_up.note_adoption(
        id,
        None,
        Step::InspectTerminal,
        if holders.is_some() {
            Problem::NotFinished
        } else {
            Problem::NotFound
        },
    );
    if let Some(holders) = holders {
        let socket = holder_socket(holders, id);
        for attempt in 1..=ADOPTION_ATTEMPTS {
            let previous = (|| {
                if let Some(record) = crate::daemon::holder_registry::recovery_candidate(
                    &socket,
                    crate::daemon::holder_registry::Kind::Terminal,
                )? {
                    let proof = host
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .proof()
                        .clone();
                    let (recovery, screen_lost) =
                        crate::terminal::inspect_holder(&socket, &record, &proof)?;
                    // A failed prior restore may already have rotated the
                    // holder's owner. Preserve that intermediate receipt too.
                    if !std::iter::once(&recovery.source)
                        .chain(&recovery.previous_sources)
                        .any(|source| {
                            super::super::model::same_authenticated_terminal(
                                source,
                                &terminal.source,
                            )
                        })
                    {
                        taking_up.note_adoption(
                            id,
                            None,
                            Step::InspectTerminal,
                            Problem::SessionMismatch,
                        );
                        return Err("holder does not retain the checkpoint's issued lineage".into());
                    }
                    return Ok((recovery, screen_lost));
                }
                Ok::<_, String>((
                    crate::terminal::holder::Recovery {
                        source: terminal.source.clone(),
                        previous_sources: terminal.previous_sources.clone(),
                        relaunches: terminal.relaunches.clone(),
                        options: terminal.options.clone(),
                        execution_environment: None,
                        execution_recipe: None,
                        archived_history: None,
                        launched_ceiling: None,
                    },
                    false,
                ))
            })();
            let (previous, screen_lost) = match previous {
                Ok(previous) => previous,
                Err(failure) => {
                    taking_up.note_adoption(id, None, Step::InspectTerminal, Problem::Unavailable);
                    error = failure;
                    break;
                }
            };
            taking_up.note_adoption(id, None, Step::RestoreTerminal, Problem::NotFinished);
            let mut session = terminal.source.clone();
            session.continuity = TerminalContinuity::RelaunchAvailable {
                recipe: session.launch.clone(),
                last_exit: None,
            };
            let hosted_before = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .terminals
                .contains_key(&id);
            match start_terminal_view(
                host,
                0,
                session,
                previous.options.clone(),
                previous.execution_environment.clone(),
                false,
                Some(socket.clone()),
                Some(previous.clone()),
            ) {
                Ok(_) => {
                    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                    if let Err(error) = state.record_adopted_original(
                        &previous,
                        screen_lost,
                        terminal.source.resume_hint.as_deref(),
                    ) {
                        tracing::warn!(terminal = %id, error = %error.message,
                            "adopted a carried terminal but could not record its lineage");
                        state.hold_original(id, format!("Terminal {id} adoption retained its original owner but lineage restoration failed: {}", error.message));
                    } else {
                        tracing::info!(terminal = %id, "adopted a terminal carried across the upgrade");
                    }
                    drop(state);
                    if parked {
                        // The selected daemon publishes execution authority
                        // after every parked worker confirms promotion.
                        return true;
                    }
                    restore_adopted_authority(host, &previous.source, &previous.previous_sources);
                    return true;
                }
                Err(failure) => {
                    taking_up.terminal_failed(id, Step::RestoreTerminal, &failure);
                    error = failure.message;
                    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                    if !hosted_before && state.terminals.contains_key(&id) {
                        // This attempt installed a worker before failing, even
                        // if its program has exited since: the holder
                        // committed to it, or its commit is
                        // ambiguous. Either way, never adopt again or retry
                        // its source publication automatically. Keep this
                        // exact original for inspection and explicit Close,
                        // with everything a successful adoption records but
                        // its execution authority. The rest of the restore
                        // does not depend on it.
                        let mut message = format!(
                            "Terminal {id} adoption retained its original owner but its source publication failed: {error}"
                        );
                        if let Err(lineage) = state.record_adopted_original(
                            &previous,
                            screen_lost,
                            terminal.source.resume_hint.as_deref(),
                        ) {
                            message.push_str(&format!(
                                "; its lineage could not be recorded: {}",
                                lineage.message
                            ));
                        }
                        tracing::warn!(terminal = %id, %error,
                            "adopted a carried terminal whose source publication failed; it is held until it is closed");
                        state.hold_original(id, message);
                        return true;
                    }
                    if state.startup_recovery().is_some() || state.original_hold(id).is_some() {
                        return false; // never re-adopt an ACK-ambiguous original
                    }
                }
            }
            // A holder that stopped listening does not start again.
            if attempt == ADOPTION_ATTEMPTS || !socket.exists() {
                break;
            }
            thread::sleep(ADOPTION_RETRY);
        }
        // A completed root is absent from the process scan, but its live
        // registered holder still owns the result. Adoption failure must not
        // reinterpret that result as permission to execute its recipe again.
        match crate::terminal::holder::evidence(&socket) {
            Ok(Some(record)) if !record.holder_gone() => {
                tracing::warn!(terminal = %id, %error,
                    "registered holder still owns this terminal; recipe fallback is refused");
                return false;
            }
            Err(evidence_error) => {
                tracing::warn!(terminal = %id, %error, %evidence_error,
                    "holder ownership could not be validated; recipe fallback is refused");
                return false;
            }
            _ => {}
        }
    }
    if !allow_restart {
        tracing::warn!(terminal = %id, %error, "confirmed continuation requires its original holder; recipe restart is refused");
        return false;
    }
    if crate::upgrade::is_worktree_setup_recipe(&terminal.source.launch) {
        tracing::warn!(terminal = %id, %error,
            "worktree setup lost its authenticated holder; its command was not replayed");
        return false;
    }
    let recipe = match crate::upgrade::checkpoint_recipe(&terminal.source, &terminal.relaunches) {
        Ok(recipe) => recipe,
        Err(unsafe_recipe) => {
            tracing::warn!(terminal = %id, %error, %unsafe_recipe,
                "could not adopt a carried terminal, which cannot safely be restarted");
            return false;
        }
    };
    let deadline = Instant::now() + ABANDONED_EXIT_GRACE;
    while let Err(survivor) =
        crate::upgrade::ensure_no_surviving_process(&terminal.source, std::process::id(), proc_root)
    {
        if Instant::now() >= deadline {
            tracing::warn!(terminal = %id, %error, %survivor,
                "could not adopt a carried terminal whose processes survive; it is not restarted beside them");
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
    tracing::warn!(terminal = %id, %error, program = %recipe.program,
        "could not adopt a carried terminal; restarting it");
    let mut session = terminal.source.clone();
    session.launch = recipe;
    session.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: session.launch.clone(),
        last_exit: None,
    };
    let previous = checkpoint_relaunch_history(
        host,
        &terminal.source,
        &terminal.previous_sources,
        &terminal.relaunches,
        &terminal.options,
    );
    let restarted = start_terminal_view(
        host,
        0,
        session,
        terminal.options.clone(),
        None,
        false,
        None,
        previous,
    )
    .and_then(|_| {
        host.lock()
            .unwrap_or_else(|p| p.into_inner())
            .adopt_upgrade_lineage(
                &terminal.source,
                &terminal.previous_sources,
                &terminal.relaunches,
            )
    });
    if let Err(error) = restarted {
        tracing::warn!(terminal = %id, error = %error.message,
            "could not restart a carried terminal");
    }
    false
}

/// Preserve the verified launch history in the new holder before a reissued
/// terminal becomes visible. A same-boot holder can keep the exact old
/// descriptors through an ordinary successor crash.
pub(super) fn checkpoint_relaunch_history(
    host: &SharedHost,
    source: &TerminalSession,
    previous_sources: &[TerminalSession],
    relaunches: &[crate::terminal_ipc::UpgradeRelaunch],
    options: &TerminalSpawnOptions,
) -> Option<crate::terminal::holder::Recovery> {
    let boot = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .boot_id
        .clone();
    std::iter::once(source)
        .chain(previous_sources)
        .all(|issued| {
            issued
                .continuity
                .live_proof()
                .is_some_and(|owner| owner.boot_id == boot)
        })
        .then(|| crate::terminal::holder::Recovery {
            source: source.clone(),
            previous_sources: previous_sources.to_vec(),
            relaunches: relaunches.to_vec(),
            options: options.clone(),
            execution_environment: None,
            execution_recipe: None,
            archived_history: None,
            launched_ceiling: None,
        })
}

/// Positively ends everything a failed restore started, so the checkpoint
/// can be replayed. Terminals it adopted are carried back to their holders
/// instead, to be adopted again by that replay.
pub(super) fn close_failed_restore(
    host: &SharedHost,
    adopted: &[TerminalId],
    holders: Option<&std::path::Path>,
) -> Result<(), String> {
    if let Some(holders) = holders {
        for &id in adopted {
            let handle = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .terminals
                .get(&id)
                .map(|record| record.handle.clone());
            if let Some(handle) = handle {
                if handle.is_completed() {
                    handle.preserve_completed_for_restart();
                } else if let Err(error) = handle.carry(holder_socket(holders, id)) {
                    tracing::warn!(terminal = %id, %error,
                        "could not return an adopted terminal to its holder after a failed restore");
                    // Completion can race the carry request. Synchronize with
                    // teardown before taking its final holder, or deliberately
                    // orphan the still-live registered PTY without a screen.
                    handle.preserve_for_restart()?;
                }
            }
        }
    }
    let (chats, terminals) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        (
            state
                .chats
                .values()
                .map(|record| record.handle())
                .collect::<Vec<_>>(),
            state
                .terminals
                .values()
                .map(|record| record.handle.clone())
                .collect::<Vec<_>>(),
        )
    };
    for chat in chats {
        if chat.native_continuity().retains_provider() {
            chat.preserve_for_restart()?;
        } else {
            chat.close()?;
        }
        if chat.owns_work() {
            return Err("Failed restore still has unconfirmed native work".into());
        }
    }
    for terminal in terminals {
        if !terminal.is_completed()
            && terminal.close_checked(true) != crate::terminal_ipc::TerminalCloseResult::Closed
        {
            return Err("Failed restore still has unconfirmed terminal processes".into());
        }
    }
    // Recovery may start again on this daemon. Wait for this attempt's
    // workers without sealing admission for the next one.
    host.services()
        .chat_workers()
        .wait_until(Instant::now() + crate::host::CHAT_JOIN_WAIT)
}

#[cfg(test)]
mod terminal_authority_restore_tests {
    use super::*;

    #[test]
    fn restore_terminal_execution_authority_preserves_valid_completed_authority_and_rejects_foreign()
     {
        use crate::{
            agent_execution::HostedSession,
            model::{BootId, HostIncarnation, HostSessionId},
        };

        let directory = tempfile::tempdir().unwrap();
        let registry =
            super::super::super::model::Registry::at(&directory.path().join("model.sqlite3"))
                .unwrap();
        let proof = |incarnation: &str| HostSessionProof {
            host_session_id: HostSessionId::new("completed-authority"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new(incarnation),
        };
        let mut state = HostState::new(proof("daemon-c"));
        state.register_client(0);
        state.install_model(registry);
        let host = Arc::new(HostLock::new(state));

        let id = TerminalId::new();
        let launch = crate::model::LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), "exit 0".into()],
            working_directory: directory.path().to_path_buf(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let completed_session = TerminalSession {
            id,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: launch.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: launch.clone(),
                last_exit: None,
            },
        };
        let handle = crate::terminal::TerminalHandle::spawn(
            completed_session.clone(),
            Default::default(),
            |_| {},
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !handle.is_completed() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(handle.is_completed(), "fixture command must exit promptly");

        host.lock()
            .unwrap()
            .finish_spawn(0, completed_session, handle, false)
            .unwrap();
        assert!(matches!(
            host.lock()
                .unwrap()
                .descriptor(0, id)
                .unwrap()
                .session
                .continuity,
            TerminalContinuity::RelaunchAvailable { .. }
        ));

        let valid_source = TerminalSession {
            id,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: launch.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::DetachedSameBoot {
                host_session_id: proof("daemon-b").host_session_id,
                boot_id: proof("daemon-b").boot_id,
                host_incarnation: proof("daemon-b").host_incarnation,
            },
        };
        let stored_valid = HostedSession::Terminal(TerminalSession {
            resume_hint: Some("observed-hint".into()),
            ..valid_source.clone()
        });
        let registry = super::super::super::agent_execution::registry(&host).unwrap();
        registry
            .lock()
            .unwrap()
            .fresh_agent_authority(&stored_valid)
            .unwrap();

        // Already-completed worker must NOT overwrite agent_authorities with
        // proofless RelaunchAvailable when lineage matches.
        restore_terminal_execution_authority(&host, &valid_source, &[]).unwrap();
        assert_eq!(
            registry
                .lock()
                .unwrap()
                .retained_agent_authority_source(id)
                .unwrap(),
            Some(stored_valid)
        );

        // Even when completed, a foreign authority row must still be detected.
        let foreign = HostedSession::Terminal(TerminalSession {
            continuity: TerminalContinuity::DetachedSameBoot {
                host_session_id: proof("unrelated").host_session_id,
                boot_id: proof("unrelated").boot_id,
                host_incarnation: proof("unrelated").host_incarnation,
            },
            ..valid_source.clone()
        });
        registry
            .lock()
            .unwrap()
            .fresh_agent_authority(&foreign)
            .unwrap();
        let error = restore_terminal_execution_authority(&host, &valid_source, &[]).unwrap_err();
        assert!(
            error.contains("belongs to another session lineage"),
            "{error}"
        );
    }
}
