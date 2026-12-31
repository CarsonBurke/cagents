//! Replacing a chat with a terminal that resumes its conversation.

use super::*;
use crate::host::agent_execution::continuation;

/// A chat that is stopping, or proved stopped, for a terminal that isn't there
/// yet. Where the terminal never comes, the chat is an ordinary one again: it
/// can be resumed, switched again or carried through an update. A terminal
/// that may still run keeps it waiting, as nothing may write beside that one.
struct Pending<'a> {
    host: &'a SharedHost,
    chat: TerminalId,
    instance: uuid::Uuid,
    terminal: TerminalId,
    handle: Handle,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        {
            let mut state = self.host.lock().unwrap_or_else(|p| p.into_inner());
            let running = state.may_still_run(self.terminal);
            let Some(record) = state.chats.get_mut(&self.chat).filter(|record| {
                record.execution_instance() == self.instance && record.returning_terminal()
            }) else {
                return;
            };
            if running {
                record.wait_for_terminal(self.terminal);
                return;
            }
            record.set_returning_terminal(false);
            state.inventory_changed();
        }
        // A helper that died has no snapshot left to give, but what its
        // windows show changes all the same.
        let generation = self.handle.snapshot(None).map_or_else(
            || self.handle.resident_generation(),
            |snapshot| snapshot.generation,
        );
        changed_owned(
            &Arc::downgrade(self.host),
            self.chat,
            self.instance,
            Update::Observed { generation },
        );
    }
}

/// Closes a replacement nobody was handed, with proof that it stopped, and
/// forgets it. Only this worker: a reused terminal ID cannot authorize removing
/// its replacement.
fn retire(
    host: &SharedHost,
    session: &crate::model::TerminalSession,
    worker: &crate::terminal::TerminalHandle,
) -> Result<(), String> {
    let proof = host.proof().clone();
    if worker.holder_identity().is_some() {
        worker.close_with_receipt(session, &proof)?;
    } else {
        worker.shutdown().map_err(|error| error.to_string())?;
    }
    let orphan = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.terminals.get(&session.id).is_some_and(|current| {
            current.handle.same_worker(worker)
                && matches_paired_terminal(&current.session, session, state.proof())
        }) {
            state.retire_terminal(session.id)
        } else {
            None
        }
    };
    drop(orphan);
    Ok(())
}

/// Clears away the terminal an earlier switch of this chat left running, as
/// another beside it would write the same conversation. No pane shows it, so
/// nobody could close it themselves.
fn retire_earlier(
    host: &SharedHost,
    client: ClientId,
    chat_id: TerminalId,
) -> Result<(), ProtocolError> {
    let (session, worker) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down() || state.chat_handoffs.contains_key(&chat_id) {
            return Ok(());
        }
        state.settle_returning_chats();
        let Some(terminal) = attached(&state, client, chat_id)?.returning_to() else {
            return Ok(());
        };
        if state.terminal_is_shown(terminal) {
            return Err(unavailable(
                "The terminal from an earlier switch is open in another pane. Continue there, or close it and switch again.",
            ));
        }
        let Some(record) = state.terminals.get(&terminal) else {
            return Err(unavailable(
                "The terminal from an earlier switch is still starting or stopping. Try again in a moment.",
            ));
        };
        (record.session.clone(), record.handle.clone())
    };
    retire(host, &session, &worker).map_err(|error| {
        unavailable(format!(
            "The terminal from an earlier switch didn't stop, so the chat wasn't switched again: {error}"
        ))
    })?;
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .settle_returning_chats();
    Ok(())
}

pub(super) fn return_terminal(
    host: &SharedHost,
    client: ClientId,
    chat_id: TerminalId,
) -> Result<ServerResponse, ProtocolError> {
    crate::host::account_lifecycle::ensure_idle(host)?;
    retire_earlier(host, client, chat_id)?;
    let (owners, closing) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down() {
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
        if record.returning_to().is_some() {
            return Err(unavailable(
                "The terminal from an earlier switch is still starting or stopping. Try again in a moment.",
            ));
        }
        if state
            .direct_chat_resumes
            .get(&chat_id)
            .is_some_and(|resume| {
                resume.permission_mode.is_some()
                    && !resume.crashed()
                    && resume.execution == ResumeExecution::Stopped(record.execution_instance())
            })
        {
            return Err(terminal_handoff_source_closed(
                record.session().launch.provider,
            ));
        }
        let owners = paired_close::Owners::capture(&state, record)?;
        let closing = capacity::Reservation::closing(host, &mut state, &owners.target.source)?;
        (owners, closing)
    };
    let handle = owners.target.handle.clone();
    let mut session = owners.target.source.clone();
    owners.require_current(host, &closing)?;
    session.launch.session_id = handle.confirmed_session_id();
    let snapshot = handle.snapshot(None).ok_or_else(|| {
        unavailable("Exact native snapshot is unavailable; no replacement was started")
    })?;
    let shown = snapshot.permission_mode_ahead();
    let recipe = continuation::mode_to_have(host, &session, &handle, shown)
        .and_then(|mode| {
            session
                .launch
                .terminal_recipe_with_permission_mode(mode.as_deref())
                .map_err(str::to_owned)
        })
        .map_err(unavailable)?;
    let execution_environment = handle.execution_environment();
    let permissions_checked =
        check_antigravity_terminal_permissions(&recipe, &execution_environment)
            .map_err(unavailable)?;
    if let Some(chats) = host.services().unfinished() {
        chats.mode_unsure(&session);
    }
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
    crate::host::agent_execution::holds::admit(
        host,
        [session.id],
        session.launch.session_id.as_deref(),
    )?;
    // Keep the admitted directory through teardown and pass it to
    // the terminal holder that will start the replacement provider.
    let registry = crate::host::agent_execution::registry(host).ok();
    let (pane, directory) = if let Some(registry) = &registry {
        let pane = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chat_handoff_pane(chat_id)
            .ok()
            .flatten();
        let directory = crate::host::agent_execution::working_directory::for_launch(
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
        record.set_returning_terminal(true);
        record.completion_observed = false;
        state.inventory_changed();
    }
    // Closing interrupts active work and waits for confirmed teardown.
    // Never start a second writer before teardown has been proved.
    let detached = crate::host::agent_execution::detached_work_on_close(host, chat_id);
    let _pending = Pending {
        host,
        chat: chat_id,
        instance: owners.target.instance,
        terminal: terminal_id,
        handle: handle.clone(),
    };
    owners.close(host, &closing, Some(detached))?;
    let snapshot = handle.snapshot(None).ok_or_else(|| {
        unavailable("Exact native final snapshot is unavailable; retirement remains unconfirmed")
    })?;
    if snapshot.session_id != session.launch.session_id {
        return Err(unavailable(
            "Provider identity changed during shutdown; retry the exact terminal handoff",
        ));
    }
    crate::host::agent_execution::stopped(host, &session).map_err(unavailable)?;
    // Autonomous policy changes can arrive while the native writer
    // shuts down. The final confirmed snapshot wins over launch flags.
    let shown = snapshot.permission_mode_ahead();
    let recipe = match continuation::mode_to_have(host, &session, &handle, shown)
        .and_then(|mode| {
            session
                .launch
                .terminal_recipe_with_permission_mode(mode.as_deref())
                .map_err(str::to_owned)
        })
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
            record.set_returning_terminal(false);
            let resume = snapshot
                .permission_mode
                .as_ref()
                .filter(|mode| {
                    ((session.launch.provider == Provider::Muse
                        && matches!(mode.as_str(), "dontAsk" | crate::agent::muse::READ_ONLY))
                        || (session.launch.provider == Provider::Antigravity
                            && Provider::Antigravity
                                .permission_modes()
                                .contains(&mode.as_str())))
                        && session.launch.session_id.is_some()
                        && record.handle().is_completed()
                        && record.handle().actor_identity().is_none()
                        && record.handle().launch_account_scope().is_ok()
                })
                .map(|mode| DirectResume {
                    source: record.current_session(),
                    execution: ResumeExecution::Stopped(owners.target.instance),
                    permission_mode: Some(mode.clone()),
                    basis: ResumeBasis::Closed,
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
    if directory.is_some() && recipe.working_directory != terminal.launch.working_directory {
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
        // The chat was this daemon's to stop, so whatever is still being taken
        // up has no part in its terminal.
        state.recovery_independence.insert(terminal_id);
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
    let (descriptor, replacement_worker) = crate::host::state::spawn_handoff_terminal(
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
    let left = session.clone();
    let publication = (|| {
        // The agent's handoff is written under the host lock.
        let mut store = registry
            .as_deref()
            .map(crate::host::model::Registry::lock_for_host_writes);
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        owners.require_locked(&state, &closing)?;
        if !state.terminals.get(&terminal_id).is_some_and(|current| {
            current.handle.same_worker(&replacement_worker)
                && matches_paired_terminal(&current.session, &descriptor.session, state.proof())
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
        let record = state
            .remove_chat(chat_id)
            .expect("validated exact attachment");
        let receipt = TerminalHandoff {
            pane,
            ..TerminalHandoff::new(
                session,
                descriptor.session.clone(),
                snapshot.generation,
                std::mem::take(&mut record.stream().subscribers),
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
            continuation::taken_over(host, &left);
            if let Some(registry) = &registry
                && managed_changed
            {
                crate::host::agent_execution::announce(host, registry);
            }
        }
        Err(error) => {
            retire(host, &descriptor.session, &replacement_worker).map_err(|cleanup| {
                unavailable(format!(
                    "{} Replacement cleanup is unconfirmed: {cleanup}",
                    error.message
                ))
            })?;
            return Err(error);
        }
    }
    Ok(ServerResponse::ChatTerminal {
        chat_id,
        session: descriptor.session,
        snapshot,
    })
}

pub(super) fn verify(
    host: &SharedHost,
    card: crate::model::CardId,
    source: TerminalId,
    terminal: crate::model::TerminalSession,
) -> Result<ServerResponse, ProtocolError> {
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
        && crate::host::agent_execution::registry(host)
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

pub(super) fn commit(
    host: &SharedHost,
    terminal_id: TerminalId,
) -> Result<ServerResponse, ProtocolError> {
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
