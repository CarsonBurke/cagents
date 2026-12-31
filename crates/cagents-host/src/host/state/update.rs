use super::*;
use crate::host::model::{AgentRunUpdateRisk, UpdateSuspension};
use crate::terminal_ipc::named::UpdateInterruptionImpactReply;
use crate::update::impact::{
    DaemonImpact, Disposition, Policy, QueuedPrompts, SessionCause, SessionImpact, SessionKind,
};

/// The caller holds the control gate. SQL and actor barriers deliberately run
/// without HostState: both may need host events to finish admitted work.
pub(in crate::host) fn inspect(
    host: &SharedHost,
    policy: Policy,
    fence_actors: bool,
) -> Result<DaemonImpact, ProtocolError> {
    let (mut impact, unsettled) = inspect_fenced(host, policy, fence_actors)?;
    impact.blockers.extend(unsettled);
    Ok(impact)
}

/// The full review fences the roster at the start of each pass and before
/// preparation. Between commands, inspect only the actor and paired terminal
/// the next command can affect. A changed inventory forces a full comparison.
pub(in crate::host) fn inspect_interruption(
    host: &SharedHost,
    id: TerminalId,
    inventory_generation: u64,
) -> Result<Option<UpdateInterruptionImpactReply>, ProtocolError> {
    let (registry, chat, terminal, preview_paired) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if !state.interruption_inventory_matches(inventory_generation) {
            return Ok(None);
        }
        let Some(record) = state.chats.get(&id) else {
            return Ok(None);
        };
        let paired = state.terminal_update_chat(&id).is_some();
        let terminal = state.terminals.get(&id).and_then(|record| {
            (!record.handle.is_completed()).then(|| {
                (
                    (id, record.handle.clone(), paired),
                    paired || record.execution_environment.is_none(),
                )
            })
        });
        (
            state.services.execution_registry(),
            record.handle(),
            terminal,
            record.handle().owns_work()
                && !record.handle().worker_stopped()
                && !record.handle().native_continuity().retains_provider(),
        )
    };
    #[cfg(target_os = "linux")]
    if chat.native_exit_pending() {
        chat.settle_lost_native_owner();
    }
    #[cfg(not(target_os = "linux"))]
    drop(chat);

    let settling = terminal.as_ref().is_some_and(|(terminal, check_input)| {
        *check_input
            && !input_settling(
                std::iter::once(terminal),
                if terminal.2 {
                    Duration::ZERO
                } else {
                    INPUT_SETTLING_PATIENCE
                },
            )
            .is_empty()
    });
    let paired = terminal
        .as_ref()
        .filter(|_| preview_paired)
        .and_then(|((_, handle, _), _)| preview_paired_terminal(id, handle));
    let (queued, risk) = if let Some(registry) = registry {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let holds = registry
            .agent_update_holds(Some(id))
            .map_err(upgrade_error)?;
        if holds.iter().any(|hold| hold.session.is_none()) {
            return Ok(None);
        }
        let queued = !holds.is_empty();
        let risk = registry
            .agent_runs_at_risk_on_restart(Some(id))
            .map_err(upgrade_error)?
            .remove(&id);
        (queued, risk)
    } else {
        (false, None)
    };
    #[cfg(target_os = "macos")]
    let unreleasable = unreleasable_codex_servers(host, Some(id));
    let can_carry = terminal.is_none() || can_carry_terminals();
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    if !state.interruption_inventory_matches(inventory_generation) {
        return Ok(None);
    }
    let Some(record) = state.chats.get(&id) else {
        return Ok(None);
    };
    let session = state.chat_upgrade_impact(
        id,
        record,
        ChatUpgradeWork {
            policy: Policy::Interrupt,
            queued,
            risk: risk.as_ref(),
            settling,
            paired: paired.as_ref(),
            can_carry,
        },
    )?;
    #[cfg(target_os = "macos")]
    let session = {
        let mut session = session;
        block_unreleasable(session.as_mut_slice(), unreleasable);
        session
    };
    Ok(session.map(|session| UpdateInterruptionImpactReply {
        paired_input_pending: session.paired_input_pending,
        session,
    }))
}

/// The impact, apart from the blockers fencing the conversations' providers
/// finds, which it returns beside it: work a provider accepted and has yet to
/// take in, or, for an update that waits for idle conversations, accepted
/// work still under way. Under the confirmed preparation these settle in
/// moments, as an interrupted turn's last output does, so the caller can ask
/// the update to try again rather than refuse after it interrupted that turn.
pub(in crate::host) fn inspect_fenced(
    host: &SharedHost,
    policy: Policy,
    fence_actors: bool,
) -> Result<(DaemonImpact, Vec<String>), ProtocolError> {
    // A refused close can leave an authenticated cleanup-only attachment.
    // Reinstall its actual running owner before previewing checkpointability;
    // never waive a pending handoff or pretend a failed close completed.
    let cleanup_failures = super::super::chat::retained_actor::recover_cleanup_attachments(host);
    #[cfg(target_os = "linux")]
    {
        let stopped = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chats
            .values()
            .filter(|record| record.handle().native_exit_pending())
            .map(|record| record.handle())
            .collect::<Vec<_>>();
        // Exit proofs and the resulting notification must run without HostState.
        for handle in stopped {
            handle.settle_lost_native_owner();
        }
    }
    let (registry, handles, mut migrations, terminals, paired) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        (
            state.services.execution_registry(),
            state
                .chats
                .iter()
                // An actor that already stopped admits nothing left to fence.
                .filter(|(_, record)| {
                    record.handle().owns_work() && !record.handle().worker_stopped()
                })
                .map(|(&id, record)| (id, record.handle()))
                .collect::<Vec<_>>(),
            state
                .chats
                .iter()
                .filter_map(|(id, record)| {
                    if !record.handle().owns_work() || record.handle().worker_stopped() {
                        return None;
                    }
                    let mut source = record.session();
                    source.native_continuity = record.handle().native_continuity();
                    if source.native_continuity.retains_provider() {
                        source.launch.session_id = record.handle().confirmed_session_id();
                    }
                    let mut launch = source.launch.clone();
                    launch.session_id = record.handle().confirmed_session_id();
                    crate::chat::protocol::align_resume_identity(&mut launch).ok()?;
                    crate::upgrade::handoff::validate_chat_source(&source, &launch).ok()?;
                    Some(crate::upgrade::handoff::Chat {
                        source,
                        launch,
                        previous_sources: state.upgrade_chats.get(id).cloned().unwrap_or_default(),
                    })
                })
                .collect::<Vec<_>>(),
            state
                .terminals
                .iter()
                // Input has to reach both terminals the update carries and
                // a conversation's terminal that it checkpoints and restarts.
                .filter(|(id, record)| {
                    !record.handle.is_completed()
                        && (record.execution_environment.is_none()
                            || state.terminal_update_chat(id).is_some())
                })
                .map(|(&id, record)| {
                    (
                        id,
                        record.handle.clone(),
                        state.terminal_update_chat(&id).is_some(),
                    )
                })
                .collect::<Vec<_>>(),
            // The terminals an update ends as it checkpoints the conversation
            // they share an id with, which does not keep its provider.
            state
                .chats
                .iter()
                .filter(|(_, record)| {
                    record.handle().owns_work()
                        && !record.handle().worker_stopped()
                        && !record.handle().native_continuity().retains_provider()
                })
                .filter_map(|(id, _)| {
                    let terminal = state.terminals.get(id)?;
                    (!terminal.handle.is_completed()).then(|| (*id, terminal.handle.clone()))
                })
                .collect::<Vec<_>>(),
        )
    };
    // Preparing, under exclusive control, one look is enough: no client can
    // send input meanwhile, and the cut itself answers busy for what a
    // program's own query leaves pending. Waiting would hold every client.
    let settling = input_settling(
        terminals.iter().filter(|(_, _, paired)| !paired),
        if fence_actors {
            Duration::ZERO
        } else {
            INPUT_SETTLING_PATIENCE
        },
    );
    let mut settling = settling;
    // Interruption checks reread the work and its owners for every command.
    // Do not charge a grace period for paired input on every such check.
    settling.extend(input_settling(
        terminals.iter().filter(|(_, _, paired)| *paired),
        Duration::ZERO,
    ));
    // Check process and restart blockers even while input is pending.
    let previews = paired
        .into_iter()
        .filter_map(|(id, handle)| {
            preview_paired_terminal(id, &handle).map(|preview| (id, preview))
        })
        .collect::<BTreeMap<_, _>>();
    let mut blockers = cleanup_failures;
    // Agents whose only outstanding work is a delivery in flight to their own
    // conversation. Runs still queued unsent are carried and hold nothing.
    let mut queued = BTreeMap::new();
    let mut agent_runs = BTreeMap::new();
    let mut queue_ready = BTreeSet::new();
    if let Some(registry) = registry {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        agent_runs = registry
            .agent_runs_at_risk_on_restart(None)
            .map_err(upgrade_error)?;
        if policy == Policy::WhenIdle {
            queue_ready = registry
                .agent_queues_ready_for_update()
                .map_err(upgrade_error)?;
        }
        for hold in registry.agent_update_holds(None).map_err(upgrade_error)? {
            match hold.session {
                Some(session) => {
                    queued.insert(session, hold.blocker);
                }
                None => blockers.push(hold.blocker),
            }
        }
        blockers.extend(
            registry
                .automation_update_blockers()
                .map_err(upgrade_error)?,
        );
    }
    if let Some(store) = crate::upgrade::handoff::Store::existing().map_err(upgrade_error)? {
        // Preparing refuses to overwrite an earlier update's unresolved
        // checkpoint. Reporting it here sends the update to a service stop,
        // which archives it, before the update interrupts anything.
        let proof = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .proof()
            .clone();
        if let Err(reason) = super::unresolved_checkpoint(&store, &proof) {
            tracing::debug!(%reason, "only a service stop can install an update");
            blockers.push(crate::update::impact::UNRESOLVED_CHECKPOINT.into());
        }
        if let Err(reason) = store.preflight_recovered(&mut migrations) {
            blockers.push(format!(
                "Upgrade recovery evidence cannot be retained: {reason}"
            ));
        }
    }
    if let Err(reason) =
        super::confirm_ended_providers(&host.lock().unwrap_or_else(|p| p.into_inner()))
    {
        tracing::debug!(%reason, "only a service stop can install an update");
        blockers.push(crate::update::impact::PROVIDER_UNCONFIRMED.into());
    }
    // A preserving update needs this as well; a service stop does not.
    if let Err(reason) = super::preservation_directory_refusal() {
        tracing::debug!(%reason, "only a service stop can install an update");
        blockers.push(crate::update::impact::PRESERVATION_UNAVAILABLE.into());
    }
    let mut unsettled = Vec::new();
    if fence_actors {
        for (id, handle) in handles {
            let readiness = match handle.check_update_readiness() {
                Ok(readiness) => readiness,
                // It stopped after being collected; the impact below reports
                // what is left of it.
                Err(_) if handle.worker_stopped() => continue,
                Err(error) => return Err(upgrade_error(error)),
            };
            match readiness {
                crate::chat::runtime::UpdateReadiness::Unready => unsettled.push(format!(
                    "Conversation {id} is still processing accepted provider work; retry after it settles."
                )),
                crate::chat::runtime::UpdateReadiness::Busy
                    if policy == Policy::WhenIdle
                        && !handle.native_continuity().retains_provider() => {
                    unsettled.push(format!("Conversation {id} has accepted work; wait for it to finish."));
                }
                _ => {}
            }
        }
    }
    // Preparing refuses a conversation whose app-server it cannot release.
    // Asked here, the update reviews stopping it before it settles any turn
    // or closes a window. A holder slow to answer is asked again by
    // preparing, so a review never waits long on one.
    #[cfg(target_os = "macos")]
    let unreleasable = unreleasable_codex_servers(host, None);
    let mut impact = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .upgrade_impact_with_agent_work(
            policy,
            &queued.keys().copied().collect(),
            &agent_runs,
            &settling,
            &previews,
        )?;
    #[cfg(target_os = "macos")]
    block_unreleasable(&mut impact.sessions, unreleasable);
    for item in &mut impact.sessions {
        if queue_ready.contains(&item.id) {
            mark_ready_queue(item);
        }
    }
    // Queued work no listed conversation will deliver still fences the update.
    for (session, blocker) in queued {
        if !impact.sessions.iter().any(|item| {
            item.id == session
                && item.kind == SessionKind::NativeChat
                && item.disposition == Disposition::WaitsForIdle
        }) {
            blockers.push(blocker);
        }
    }
    impact.blockers.extend(blockers);
    Ok((impact, unsettled))
}

#[cfg(target_os = "macos")]
fn unreleasable_codex_servers(
    host: &SharedHost,
    target: Option<TerminalId>,
) -> BTreeSet<TerminalId> {
    let releases = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .chats
            .iter()
            .filter(|&(&id, record)| {
                target.is_none_or(|target| target == id)
                    && record.handle().owns_work()
                    && !record.handle().worker_stopped()
                    && state.releases_codex_server(id, record)
            })
            .map(|(&id, record)| (id, record.handle()))
            .collect::<Vec<_>>()
    };
    // Asked all at once, so one slow holder costs the others nothing.
    let asked = releases
        .into_iter()
        .map(|(id, handle)| (id, handle.ask_update_release()))
        .collect::<Vec<_>>();
    let deadline = Instant::now() + RELEASE_PATIENCE;
    asked
        .into_iter()
        .filter_map(|(id, asked)| {
            let reason = match asked {
                Ok(answer) => answer?.refusal(deadline)?,
                Err(reason) => reason,
            };
            tracing::debug!(conversation = %id, %reason, "an update cannot release this conversation's app-server");
            Some(id)
        })
        .collect::<BTreeSet<_>>()
}

fn preview_paired_terminal(
    id: TerminalId,
    handle: &crate::terminal::TerminalHandle,
) -> Option<crate::terminal::UpgradePreview> {
    match handle.preview_upgrade() {
        Ok(preview) => Some(preview),
        // Preparing looks again and refuses what it cannot checkpoint.
        Err(error) => {
            tracing::debug!(terminal = %id, %error, "update review could not inspect a conversation's terminal");
            None
        }
    }
}

fn can_carry_terminals() -> bool {
    // Holder transport resolves long addresses through a private directory
    // FD; the full UUID endpoint need not fit directly in sockaddr_un.
    holder_directory()
        .is_ok_and(|directory| crate::secure_file::prepare_private_directory(&directory).is_ok())
}

struct ChatUpgradeWork<'a> {
    policy: Policy,
    queued: bool,
    risk: Option<&'a AgentRunUpdateRisk>,
    settling: bool,
    paired: Option<&'a crate::terminal::UpgradePreview>,
    can_carry: bool,
}

/// How long input has to stay unsettled in a terminal before the update
/// waits for it. A person typing or a program's query settles in moments;
/// only input its program is not reading outlasts this.
const INPUT_SETTLING_PATIENCE: Duration = Duration::from_millis(250);
/// How long a review waits, in all, for native holders to say whether they
/// can release their app-servers. Each answers from its actor's command loop.
#[cfg(target_os = "macos")]
const RELEASE_PATIENCE: Duration = Duration::from_millis(500);
/// How long to leave a terminal between asking it again.
const INPUT_SETTLING_PAUSE: Duration = Duration::from_millis(20);

/// The terminals among `terminals` whose input stays short of their
/// programs for `patience`, which preparing them would
/// refuse to checkpoint. Reading a terminal's settling is a load of what its
/// worker published, so this sends no terminal anything, holds no lock, and
/// returns at once when nothing is settling.
fn input_settling<'a>(
    terminals: impl Iterator<Item = &'a (TerminalId, crate::terminal::TerminalHandle, bool)>,
    patience: Duration,
) -> BTreeSet<TerminalId> {
    let deadline = Instant::now() + patience;
    let mut settling: Vec<_> = terminals.collect();
    loop {
        settling.retain(|(_, handle, _)| handle.input_settling().is_some());
        if settling.is_empty() || Instant::now() + INPUT_SETTLING_PAUSE >= deadline {
            return settling.into_iter().map(|(id, _, _)| *id).collect();
        }
        thread::sleep(INPUT_SETTLING_PAUSE);
    }
}

/// Records, before the source prepares, each agent run the confirmed impact
/// warned about: a turn this update carries to the next daemon, or one still
/// unsettled, whose outcome no daemon will be able to record. Whichever daemon
/// serves next then settles it as the update's and goes on to the prompts
/// queued behind it. Returns the runs, so a refused preparation can withdraw
/// the marks while this daemon keeps serving them.
pub(in crate::host) fn mark_carried_agent_runs(
    host: &SharedHost,
    impact: &DaemonImpact,
) -> Result<Vec<crate::model::RunId>, ProtocolError> {
    let Some(registry) = host.services().execution_registry() else {
        return Ok(Vec::new());
    };
    let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let at_risk = registry
        .agent_runs_at_risk_on_restart(None)
        .map_err(upgrade_error)?;
    // Only a conversation that keeps running carries its turn; the update
    // stops the process of any other.
    let runs: Vec<_> = impact
        .sessions
        .iter()
        .filter(|item| item.kind == SessionKind::NativeChat && item.reason.unconfirmed_agent_run())
        .filter_map(|item| {
            let suspension = if item.disposition == Disposition::Continues {
                UpdateSuspension::Carried
            } else {
                UpdateSuspension::Stopped
            };
            Some((at_risk.get(&item.id)?, suspension))
        })
        .flat_map(|(risk, suspension)| risk.runs.iter().map(move |run| (*run, suspension)))
        .collect();
    registry
        .mark_update_carried_runs(&runs, crate::chat::now_ms().unwrap_or(0))
        .map_err(upgrade_error)
}

/// Withdraws [`mark_carried_agent_runs`]' marks after a refused preparation.
pub(in crate::host) fn clear_carried_agent_runs(host: &SharedHost, runs: &[crate::model::RunId]) {
    let registry = host.services().execution_registry();
    if let Some(registry) = registry
        && let Err(error) = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear_update_carried_runs(runs)
    {
        tracing::warn!(%error, "a refused update left its marks on agent runs it carried");
    }
}

/// Blocks the conversations in `unreleasable`, unless something else already
/// blocks one.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn block_unreleasable(sessions: &mut [SessionImpact], unreleasable: BTreeSet<TerminalId>) {
    for item in sessions {
        if item.kind == SessionKind::NativeChat
            && item.disposition != Disposition::Blocked
            && unreleasable.contains(&item.id)
        {
            item.disposition = Disposition::Blocked;
            item.reason = SessionCause::DetachedWorkCannotCarry;
        }
    }
}

fn mark_ready_queue(item: &mut SessionImpact) {
    if item.kind == SessionKind::NativeChat
        && item.disposition == Disposition::Resumes
        && item.checkpointed()
        && !item.reason.unconfirmed_agent_run()
    {
        item.reason = SessionCause::QueuedPromptsReady;
    }
}

impl HostState {
    fn interruption_inventory_matches(&mut self, generation: u64) -> bool {
        // Completion can first become visible during an inspection, without
        // an inventory mutation having advanced the generation yet.
        self.inventory_count();
        self.inventory_generation == generation
            && self.native_closing.is_empty()
            && self.spawning.is_empty()
            && self.chat_spawning.is_empty()
            && self
                .chat_handoffs
                .values()
                .all(|receipt| receipt.unacknowledgeable(Instant::now()))
    }

    /// A history reader can share an ID with a live terminal without owning
    /// its processes. A pending return still owns the handoff.
    fn terminal_update_chat(&self, id: &TerminalId) -> Option<&super::super::chat::Record> {
        self.chats
            .get(id)
            .filter(|chat| chat.handle().owns_work() || chat.returning_terminal())
    }

    pub(super) fn terminal_keeps_running(&self, id: &TerminalId, record: &TerminalRecord) -> bool {
        match self.terminal_update_chat(id) {
            Some(chat) => chat.handle().native_continuity().retains_provider(),
            None => record.execution_environment.is_none(),
        }
    }

    /// Whether preparing a preserving update releases this conversation's
    /// Codex app-server from its native holder to keep its detached work
    /// running, which only a holder that observed that exact server can do.
    #[cfg(target_os = "macos")]
    pub(super) fn releases_codex_server(
        &self,
        id: TerminalId,
        record: &super::super::chat::Record,
    ) -> bool {
        !record.handle().native_continuity().retains_provider()
            && super::super::chat::owns_codex_listener(&record.session())
            && record.session().terminal.is_none()
            && record.paired_terminal.is_none()
            && self
                .terminals
                .get(&id)
                .is_none_or(|terminal| terminal.handle.is_completed())
    }

    /// The Codex process a checkpoint restarts in this conversation's own
    /// terminal, which the update ends rather than `carried`: `None` for any
    /// other conversation. `source` and `launch` are the conversation as it
    /// is checkpointed; `observed` is the agent in the terminal's
    /// foreground, for a conversation that recorded none.
    pub(in crate::host) fn paired_codex_source(
        &self,
        source: &crate::chat::Session,
        launch: &crate::chat::Launch,
        record: &super::super::chat::Record,
        carried: bool,
        observed: impl FnOnce(&TerminalRecord) -> Option<crate::model::agent_recovery::AgentProcess>,
    ) -> Result<Option<crate::model::agent_recovery::AgentProcess>, String> {
        let Some(terminal) = self
            .terminals
            .get(&source.id)
            .filter(|terminal| !terminal.handle.is_completed())
        else {
            return Ok(None);
        };
        if launch.provider != crate::agent::Provider::Codex || carried {
            return Ok(None);
        }
        if source.proof.as_ref() != Some(self.proof())
            || source
                .terminal
                .as_ref()
                .map(|terminal| (terminal.id, terminal.continuity.live_proof()))
                != Some((source.id, Some(self.proof().clone())))
        {
            return Err("The paired Codex terminal ownership changed".into());
        }
        record
            .source_process
            .clone()
            .or_else(|| observed(terminal))
            .ok_or_else(|| "The paired Codex chat has no confirmed source process".into())
            .map(Some)
    }

    /// Why preparing would refuse to checkpoint the terminal this
    /// conversation shares its id with, as `preview` found it, or `None` when
    /// it would restart. `source` and `launch` are the conversation as it is
    /// checkpointed.
    fn paired_terminal_refusal(
        &self,
        record: &super::super::chat::Record,
        source: &crate::chat::Session,
        launch: &crate::chat::Launch,
        preview: &crate::terminal::UpgradePreview,
    ) -> Option<SessionCause> {
        let terminal = self
            .terminals
            .get(&source.id)
            .filter(|terminal| !terminal.handle.is_completed())?;
        if let Some(refusal) = &preview.refusal {
            tracing::debug!(terminal = %source.id, %refusal, "update review found a terminal preparing refuses");
            return Some(SessionCause::PairedTerminalCannotCarry);
        }
        // Read as the preview found it: asking the terminal again here would
        // hold every client for a worker's answer on each look.
        let selected = match self
            .paired_codex_source(source, launch, record, false, |_| preview.agent.clone())
        {
            Ok(selected) => selected,
            Err(reason) => return Some(SessionCause::Detail(reason)),
        };
        let chat = crate::upgrade::handoff::Chat {
            source: source.clone(),
            launch: launch.clone(),
            previous_sources: Vec::new(),
        };
        let descriptor = match self.descriptor(0, source.id) {
            Ok(descriptor) => descriptor.session,
            Err(error) => return Some(SessionCause::Detail(error.message)),
        };
        let native_handle = record.handle();
        match super::terminal_checkpoint(
            &descriptor,
            &terminal.handle,
            preview,
            || preview.agent.clone(),
            selected.as_ref().map(|selected| super::PairedCodex {
                selected,
                native: &native_handle,
                chat: &chat,
            }),
            terminal.execution_environment.as_ref(),
            &mut terminal.upgrade_relaunches.clone(),
            // A confirmed update never relaunches an agent in place of its
            // conversation.
            false,
        ) {
            Ok(Some(_)) => None,
            Ok(None) => Some(SessionCause::PairedTerminalCannotCarry),
            Err(error) => Some(SessionCause::Detail(error.message)),
        }
    }

    /// Whether a resident terminal is still actively pinned or owned by in-memory
    /// daemon state (live subscribers, startup custody, or a chat/handoff).
    pub(in crate::host) fn terminal_retirement_pinned_in_state(
        &self,
        id: TerminalId,
        handle: &crate::terminal::TerminalHandle,
    ) -> bool {
        self.startup_custody.contains(&id)
            || self.publication_pending.contains_key(&id)
            || self.presentation.has_subscribers(id)
            || self.chats.contains_key(&id)
            || self.chats.values().any(|record| {
                record
                    .paired_terminal
                    .as_ref()
                    .is_some_and(|paired| paired.same_worker(handle))
            })
            || self.chat_handoffs.contains_key(&id)
            || self
                .chat_handoffs
                .values()
                .any(|receipt| receipt.replacement().id == id)
            || self.chat_spawning.contains_key(&id)
            || self.chat_bindings.contains_key(&id)
            || self.native_closing.contains_key(&id)
            || self.native_actor_startups.contains_key(&id)
            || self.handoff_terminals.contains_key(&id)
            || !self.native_adoption_failures.is_empty()
            || super::super::chat::terminal_claim_pending(self, id)
    }

    /// Human-readable identifier for a terminal holding up retirement cleanup.
    pub(in crate::host) fn terminal_retirement_label(&self, id: TerminalId) -> String {
        let title = self
            .descriptor(0, id)
            .ok()
            .and_then(|descriptor| descriptor.title)
            .filter(|title| !title.trim().is_empty())
            .or_else(|| {
                self.terminals.get(&id).map(|record| {
                    display_title(
                        record
                            .conversation_title
                            .as_ref()
                            .map(|(_, title)| title.as_str())
                            .unwrap_or(&record.session.launch.program),
                        &record.session.launch.working_directory,
                    )
                })
            });
        match title {
            Some(title) => format!("{title} ({id})"),
            None => id.to_string(),
        }
    }

    /// Whether this conversation's provider stopped and left
    /// nothing for an update to carry: no live process, no retained server
    /// and no cleanup still owed. Its failure stays on record so the window
    /// can show it, but the record is all that is left, and the window
    /// restarts the saved conversation the same way it does after any daemon
    /// restart. A durable owner is different while its server is still live or
    /// holds an active turn, and only an explicit close can release it.
    ///
    /// Claude's helper outlives its provider, holding the transcript, the
    /// queue and what the provider left running. The exit preserves it like
    /// any other helper, and the next daemon finds it stopped as this one did,
    /// so it stands in the way of nothing. One that can't be reached can't be
    /// preserved.
    pub(in crate::host) fn provider_ended(
        &self,
        id: TerminalId,
        record: &super::super::chat::Record,
    ) -> bool {
        let reconnects = |continuity: &crate::chat::NativeContinuity| {
            matches!(continuity, crate::chat::NativeContinuity::ReconnectOnly)
        };
        let hold = record.handle().work_hold();
        let idle = !record.handle().update_activity().0 && !hold.turn && hold.subagents.is_empty();
        let helper_remains = record.handle().is_remote()
            && record
                .handle()
                .native_continuity()
                .is_supported_retained_actor()
            && !record.handle().is_close_only()
            && !record.handle().lost_helper()
            && !record.handle().is_out_of_reach();
        let nothing_remains = || {
            (reconnects(&record.session().native_continuity)
                || record.session().owns_codex_listener()
                || idle)
                && (reconnects(&record.handle().native_continuity())
                    || record.handle().provider_parked()
                    || idle)
                && matches!(
                    super::super::chat::has_native_owner(&record.session()),
                    Ok(false)
                )
        };
        record.handle().is_completed()
            && !record.handle().is_read_only_history()
            // Opened again, it would go on by itself before its permission mode
            // is back. This can go once opening it names the sandbox and the
            // approvals, and pauses its goal.
            && !record.handle().may_begin_when_reopened()
            // Nor can it be given a mode where the last one isn't known.
            && !super::super::agent_execution::continuation::ended_mode_unknown(
                &record.session(),
                &record.handle(),
            )
            && !record.returning_terminal()
            && !self.native_closing.contains_key(&id)
            && (helper_remains || nothing_remains())
            // A terminal still running under this conversation is checkpointed
            // from the chat's confirmed identity, which a stopped actor no
            // longer vouches for.
            && self
                .terminals
                .get(&id)
                .is_none_or(|terminal| terminal.handle.is_completed())
            && record
                .paired_terminal
                .as_ref()
                .is_none_or(|terminal| terminal.is_completed())
    }

    #[cfg(test)]
    pub(crate) fn upgrade_impact(&mut self, policy: Policy) -> Result<DaemonImpact, ProtocolError> {
        self.upgrade_impact_with_agent_work(
            policy,
            &BTreeSet::new(),
            &BTreeMap::new(),
            &BTreeSet::new(),
            &BTreeMap::new(),
        )
    }

    /// `queued` names conversations with a delivery in flight: a run a
    /// dispatcher has claimed but the provider has not yet started. A claimed
    /// run is never redispatched after a restart, so the update waits for
    /// each one to receive it, under either policy; interrupting its turn
    /// would not deliver it. Runs still queued unsent are not named: they
    /// follow their agent through the restart. `settling` names terminals
    /// whose input has yet to reach their programs: the update waits for
    /// each one it carries or checkpoints, under either policy. `paired` is
    /// what the terminals sharing an ID with a conversation were last seen
    /// running, when the update needs to restart them with that conversation.
    pub(in crate::host) fn upgrade_impact_with_agent_work(
        &mut self,
        policy: Policy,
        queued: &BTreeSet<TerminalId>,
        agent_runs: &BTreeMap<TerminalId, AgentRunUpdateRisk>,
        settling: &BTreeSet<TerminalId>,
        paired: &BTreeMap<TerminalId, crate::terminal::UpgradePreview>,
    ) -> Result<DaemonImpact, ProtocolError> {
        let capability = self
            .shutdown_preflight(Instant::now())
            .map_err(|outcome| upgrade_error(format!("Cannot inspect update impact: {outcome:?}")))?
            .capability;
        let mut impact = DaemonImpact {
            capability,
            policy,
            sessions: Vec::new(),
            blockers: Vec::new(),
        };
        let can_carry = can_carry_terminals();
        if !self.native_closing.is_empty() {
            impact
                .blockers
                .push(crate::update::impact::SESSION_CLOSING.into());
        }
        if !self.spawning.is_empty() || !self.chat_spawning.is_empty() {
            impact
                .blockers
                .push(crate::update::impact::SESSION_OPENING.into());
        }
        if self
            .chat_handoffs
            .values()
            .any(|receipt| !receipt.unacknowledgeable(Instant::now()))
        {
            impact
                .blockers
                .push("Finish saving the pending return to terminal.".into());
        }
        for (&id, record) in &self.terminals {
            if record.handle.is_completed() || self.terminal_update_chat(&id).is_some() {
                continue;
            }
            let source = self.descriptor(0, id)?.session;
            let (disposition, reason) = if record.execution_environment.is_none()
                && record.handle.holder_identity().is_some()
                && can_carry
            {
                if settling.contains(&id) {
                    (
                        Disposition::WaitsForIdle,
                        SessionCause::TerminalInputSettling,
                    )
                } else {
                    (
                        Disposition::Continues,
                        "The terminal and its running processes stay alive.".into(),
                    )
                }
            } else {
                (
                    Disposition::Blocked,
                    "This terminal cannot preserve its live process through this update; it can reopen stopped after confirmation.".into(),
                )
            };
            impact.sessions.push(SessionImpact {
                id,
                kind: SessionKind::Terminal,
                title: display_title(
                    record
                        .conversation_title
                        .as_ref()
                        .map(|(_, title)| title.as_str())
                        .unwrap_or(&source.launch.program),
                    &source.launch.working_directory,
                ),
                // Bind consent to this terminal's own owner, never the
                // daemon-wide generation: another session opening or closing
                // must not revoke a review of this one.
                identity: identity(&(record.handle.execution_instance(), &source))?,
                disposition,
                reason,
                paired_input_pending: false,
                input_only_consent: None,
                interrupted_subagents: Vec::new(),
            });
        }
        for (&id, record) in &self.chats {
            if let Some(session) = self.chat_upgrade_impact(
                id,
                record,
                ChatUpgradeWork {
                    policy,
                    queued: queued.contains(&id),
                    risk: agent_runs.get(&id),
                    settling: settling.contains(&id),
                    paired: paired.get(&id),
                    can_carry,
                },
            )? {
                impact.sessions.push(session);
            }
        }
        impact
            .sessions
            .sort_by_key(|session| (session.kind, session.id));
        Ok(impact)
    }

    fn chat_upgrade_impact(
        &self,
        id: TerminalId,
        record: &super::super::chat::Record,
        work: ChatUpgradeWork<'_>,
    ) -> Result<Option<SessionImpact>, ProtocolError> {
        let ChatUpgradeWork {
            policy,
            queued,
            risk,
            settling,
            paired,
            can_carry,
        } = work;
        let provider_ended = self.provider_ended(id, record);
        if !(record.handle().owns_work()
            || record.returning_terminal()
            || (provider_ended
                && record.session().owns_codex_listener()
                && record.handle().confirmed_session_id().is_some()))
        {
            return Ok(None);
        }
        let (busy, ready) = record.handle().update_activity();
        let stops = record.handle().background_stops();
        let hold = record.handle().work_hold();
        let has_live_paired_terminal = self
            .terminals
            .get(&id)
            .is_some_and(|terminal| !terminal.handle.is_completed())
            || record
                .paired_terminal
                .as_ref()
                .is_some_and(|terminal| !terminal.is_completed());
        let idle_parkable = ready
            && !busy
            && !queued
            && !hold.turn
            && hold.subagents.is_empty()
            && stops.subagents.is_empty()
            && !has_live_paired_terminal;
        let confirmed = record.handle().confirmed_session_id();
        let mut launch = record.session().launch.clone();
        launch.session_id = confirmed.clone();
        let aligned = crate::chat::protocol::align_resume_identity(&mut launch).is_ok();
        let continuity = record.handle().native_continuity();
        let durable = continuity.retains_provider();
        let actor = record.handle().actor_identity();
        let retained_claude = matches!(
            continuity,
            crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 }
        ) && actor.is_some();
        let hosted_source = !super::super::chat::owns_codex_listener(&record.session())
            && self
                .terminals
                .get(&id)
                .is_some_and(|terminal| !terminal.handle.is_completed());
        let environment = super::super::chat::validate_upgrade_environment(
            &launch,
            hosted_source,
            &record.handle(),
        );
        // Preview the same issued source that preparation checkpoints.
        // A lagging presentation capability is not the installed helper's
        // ownership; obtain that capability from this exact live handle.
        let mut source = record.session();
        source.native_continuity = continuity;
        if source.native_continuity.retains_provider() {
            source.launch.session_id = confirmed.clone();
        }
        let migration = crate::upgrade::handoff::validate_chat_source(&source, &launch);
        let paired_refusal = || {
            paired
                .and_then(|preview| self.paired_terminal_refusal(record, &source, &launch, preview))
        };
        let agent_warning = |stops: bool| {
            let risk = risk.filter(|risk| {
                crate::agent_execution::same_chat_process(&risk.session, &record.session())
            })?;
            if retained_claude
                && actor
                    .as_ref()
                    .is_some_and(|identity| identity.instance == record.execution_instance())
            {
                let retained = record.handle().retained_runs();
                if risk.runs.iter().all(|run| retained.contains(run)) {
                    return None;
                }
            }
            // This daemon suspends a run for the update rather than
            // interrupting it, so the prompts queued behind it are kept.
            // A turn the update stops carries on after it, unless an
            // automation or a person decides what the agent does next; one
            // the update carries goes on, its end unrecorded.
            Some(SessionCause::AgentRunUnconfirmed {
                queued_prompts: if stops && risk.continues {
                    if risk.queued_prompts {
                        QueuedPrompts::ContinuesWithQueue
                    } else {
                        QueuedPrompts::Continues
                    }
                } else if risk.queued_prompts {
                    QueuedPrompts::Kept
                } else {
                    QueuedPrompts::None
                },
            })
        };
        let (disposition, reason) = if record.returning_terminal() {
            (Disposition::Blocked, SessionCause::ReturningToTerminal)
        } else if provider_ended {
            (Disposition::Resumes, SessionCause::ProviderEnded)
        } else if record.handle().worker_stopped() {
            (Disposition::Blocked, SessionCause::UnsettledProvider)
        } else if let Err(reason) = migration {
            (
                Disposition::Blocked,
                if idle_parkable {
                    SessionCause::idle_cannot_carry(reason)
                } else {
                    SessionCause::Detail(reason)
                },
            )
        } else if let Err(reason) = environment {
            (
                Disposition::Blocked,
                if idle_parkable {
                    SessionCause::idle_cannot_carry(reason)
                } else {
                    SessionCause::Detail(reason)
                },
            )
        } else if !ready {
            (Disposition::Blocked, SessionCause::ProviderStarting)
        } else if (!aligned || launch.terminal_recipe().is_none()) && !retained_claude {
            (
                Disposition::Blocked,
                if idle_parkable {
                    SessionCause::idle_cannot_carry(
                        "Native chat has no exact resumable provider identity",
                    )
                } else {
                    SessionCause::Detail(
                        "Its conversation is still active and has not recorded a resume ID yet."
                            .into(),
                    )
                },
            )
        } else if durable
            && self.terminals.get(&id).is_some_and(|terminal| {
                !terminal.handle.is_completed()
                    && (!can_carry || terminal.handle.holder_identity().is_none())
            })
        {
            (
                Disposition::Blocked,
                SessionCause::PairedTerminalCannotCarry,
            )
        } else if let Some(reason) = paired_refusal() {
            (Disposition::Blocked, reason)
        } else if queued {
            (Disposition::WaitsForIdle, SessionCause::PendingDelivery)
        } else if durable {
            (
                Disposition::Continues,
                agent_warning(false).unwrap_or_else(|| {
                    "The provider, active turn, and pending approvals stay alive while the application reconnects.".into()
                }),
            )
        } else if busy {
            match policy {
                Policy::WhenIdle => (
                    Disposition::WaitsForIdle,
                    agent_warning(true).unwrap_or_else(|| waits_for_idle_reason(&hold).into()),
                ),
                Policy::Interrupt => {
                    let warning = agent_warning(true);
                    // An agent's run is stopped with the update's own
                    // suspension, which never takes a background
                    // subagent with it.
                    if stops.stoppable(warning.is_some()) {
                        (
                            Disposition::Interrupted,
                            warning.unwrap_or_else(|| interrupted_reason(&hold).into()),
                        )
                    } else {
                        (
                            Disposition::WaitsForIdle,
                            SessionCause::BackgroundUnstoppable,
                        )
                    }
                }
            }
        } else {
            (
                Disposition::Resumes,
                agent_warning(true).unwrap_or_else(|| {
                    "The saved conversation will reopen with a new provider process.".into()
                }),
            )
        };
        Ok(Some(SessionImpact {
            id,
            kind: SessionKind::NativeChat,
            title: display_title(
                record
                    .handle()
                    .title()
                    .as_deref()
                    .unwrap_or(crate::workspace_model::NEW_CHAT),
                &record.session().launch.recipe.working_directory,
            ),
            // The paired console shares this id and is not listed on its
            // own; a replacement console process is a different owner.
            identity: identity(&(
                record.execution_instance(),
                self.terminals
                    .get(&id)
                    .map(|terminal| terminal.handle.execution_instance()),
                &record.session(),
                confirmed,
                record.handle().native_continuity(),
            ))?,
            disposition,
            reason,
            paired_input_pending: disposition != Disposition::Blocked
                && !provider_ended
                && settling,
            input_only_consent: None,
            // Every background subagent the interruption stops, whether
            // on its own, with the turn, or as the update ends the
            // provider's process.
            interrupted_subagents: if disposition == Disposition::Interrupted {
                let mut stopped = record.handle().interrupt_subagents();
                for id in stops.subagents {
                    if !stopped.contains(&id) {
                        stopped.push(id);
                    }
                }
                stopped
            } else {
                Vec::new()
            },
        }))
    }
}

/// Waiting for idle can last as long as a subagent's own background work,
/// which may never end after the conversation's turn has, so the reason
/// names any such subagent and how to update sooner.
fn waits_for_idle_reason(hold: &crate::chat::WorkHold) -> String {
    let wait = "The update will wait for this conversation to become idle, then resume it.";
    let held = hold.beyond_turn();
    if held.is_empty() {
        return wait.into();
    }
    format!(
        "{wait} {} To update sooner, stop {}, or choose to interrupt instead.",
        held.detail(),
        held.where_to_stop()
    )
}

/// What updating now stops. A turn is mentioned only while one is under way.
fn interrupted_reason(hold: &crate::chat::WorkHold) -> String {
    let held = hold.subagents();
    match (hold.turn, held.is_empty()) {
        (true, true) => {
            "The active turn will be interrupted; the saved conversation will resume.".into()
        }
        (false, true) => {
            "Work under way will be interrupted; the saved conversation will resume.".into()
        }
        (true, false) => format!(
            "The update will interrupt the active turn and stop {}; background work will not resume automatically. The saved conversation will resume.",
            held.counted()
        ),
        (false, false) => format!(
            "The update will stop {}; background work will not resume automatically. The saved conversation will resume.",
            held.counted()
        ),
    }
}

fn display_title(name: &str, directory: &std::path::Path) -> String {
    let clean = |text: &str| {
        text.chars()
            .filter(|character| !character.is_control())
            .take(80)
            .collect::<String>()
    };
    let directory = directory.file_name().unwrap_or_default().to_string_lossy();
    format!("{} · {}", clean(name), clean(&directory))
}

fn identity(value: &impl serde::Serialize) -> Result<String, ProtocolError> {
    let bytes = serde_json::to_vec(value).map_err(|error| upgrade_error(error.to_string()))?;
    Ok(crate::digest::sha256_hex(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{HeldSubagent, WorkHold};

    fn hold(turn: bool, agents: &[(&str, bool)]) -> WorkHold {
        WorkHold {
            turn,
            subagents: agents
                .iter()
                .map(|&(name, waiting)| HeldSubagent {
                    name: name.into(),
                    waiting,
                })
                .collect(),
        }
    }

    #[test]
    fn a_conversation_whose_server_cannot_be_released_blocks_the_review() {
        let row = |kind, disposition, reason: &str| SessionImpact {
            id: TerminalId::new(),
            kind,
            title: String::new(),
            identity: String::new(),
            disposition,
            reason: reason.into(),
            paired_input_pending: false,
            input_only_consent: None,
            interrupted_subagents: Vec::new(),
        };
        let mut sessions = vec![
            row(
                SessionKind::NativeChat,
                Disposition::Interrupted,
                "interrupted",
            ),
            row(
                SessionKind::NativeChat,
                Disposition::Blocked,
                "already blocked",
            ),
            row(SessionKind::NativeChat, Disposition::Resumes, "resumes"),
            row(SessionKind::Terminal, Disposition::Continues, "a terminal"),
        ];
        let unreleasable = [0, 1, 3].map(|i| sessions[i].id).into();
        block_unreleasable(&mut sessions, unreleasable);
        assert_eq!(
            (sessions[0].disposition, &sessions[0].reason),
            (Disposition::Blocked, &SessionCause::DetachedWorkCannotCarry)
        );
        // Its first reason stays, and a releasable conversation is untouched.
        assert_eq!(
            sessions[1].reason,
            SessionCause::Detail("already blocked".into())
        );
        assert_eq!(sessions[2].disposition, Disposition::Resumes);
        // Only a conversation's row is blocked.
        assert_eq!(sessions[3].disposition, Disposition::Continues);
    }

    #[test]
    fn a_ready_queue_does_not_change_the_checkpoint_scope_of_an_ended_provider() {
        let mut item = SessionImpact {
            id: TerminalId::new(),
            kind: SessionKind::NativeChat,
            title: String::new(),
            identity: String::new(),
            disposition: Disposition::Resumes,
            reason: SessionCause::ProviderEnded,
            paired_input_pending: false,
            input_only_consent: None,
            interrupted_subagents: Vec::new(),
        };
        mark_ready_queue(&mut item);
        assert_eq!(item.reason, SessionCause::ProviderEnded);
        assert!(!item.checkpointed());
        item.reason = "The conversation will resume".into();
        mark_ready_queue(&mut item);
        assert_eq!(item.reason, SessionCause::QueuedPromptsReady);
        assert!(item.checkpointed());
    }

    #[test]
    fn waiting_for_idle_names_a_waiting_subagent_and_how_to_update_sooner() {
        assert_eq!(
            waits_for_idle_reason(&hold(false, &[("Run the dev server", true)])),
            "The update will wait for this conversation to become idle, then resume it. Background subagent \u{201c}Run the dev server\u{201d} is waiting on its own background work, which may not finish on its own. To update sooner, stop it from the inspector's Agents section, or choose to interrupt instead."
        );
        // A turn's running subagents end with it; only a waiting one is news.
        assert_eq!(
            waits_for_idle_reason(&hold(true, &[("Audit the parser", false)])),
            "The update will wait for this conversation to become idle, then resume it."
        );
        assert!(
            waits_for_idle_reason(&hold(
                true,
                &[("Audit the parser", false), ("Run the dev server", true)]
            ))
            .contains("Background subagent \u{201c}Run the dev server\u{201d} is waiting")
        );
    }

    #[test]
    fn interrupting_mentions_a_turn_only_when_one_is_active_and_never_calls_waiting_running() {
        assert_eq!(
            interrupted_reason(&hold(false, &[("Run the dev server", true)])),
            "The update will stop 1 waiting background subagent (\u{201c}Run the dev server\u{201d}); background work will not resume automatically. The saved conversation will resume."
        );
        assert_eq!(
            interrupted_reason(&hold(
                true,
                &[("Audit the parser", false), ("Run the dev server", true)]
            )),
            "The update will interrupt the active turn and stop 1 running and 1 waiting background subagent (\u{201c}Audit the parser\u{201d} and \u{201c}Run the dev server\u{201d}); background work will not resume automatically. The saved conversation will resume."
        );
        assert_eq!(
            interrupted_reason(&hold(true, &[])),
            "The active turn will be interrupted; the saved conversation will resume."
        );
    }

    #[test]
    fn dead_or_broken_idle_chats_unblock_while_active_and_queued_work_stay_protected() {
        use crate::agent::Provider;
        use crate::chat::protocol::{Adapter, ProcessSpec, Step, TransportSpec};
        use crate::chat::{Command, Event, Launch, NativeContinuity, Session};
        use crate::model::{
            BootId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe,
        };

        struct FixtureAdapter {
            busy: bool,
        }

        impl Adapter for FixtureAdapter {
            fn initialize(&mut self) -> Result<Step, String> {
                let mut events = vec![Event::Ready(true)];
                if self.busy {
                    events.push(Event::Status {
                        busy: true,
                        detail: String::new(),
                    });
                }
                Ok(Step {
                    events,
                    ..Default::default()
                })
            }
            fn command(&mut self, command: Command) -> Result<Step, String> {
                // An interrupted turn ends, so closing a busy chat does not
                // wait for one that never will.
                let mut events = Vec::new();
                if self.busy && matches!(command, Command::Interrupt) {
                    self.busy = false;
                    events.push(Event::Status {
                        busy: false,
                        detail: String::new(),
                    });
                }
                Ok(Step {
                    events,
                    ..Default::default()
                })
            }
            fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
                Ok(Step::default())
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("update-unblock-test"),
            boot_id: BootId::new("update-unblock-test"),
            host_incarnation: HostIncarnation::new("update-unblock-test"),
        };

        let start_handle = |program: &str, args: Vec<String>, busy: bool| {
            let spec = ProcessSpec {
                stdout_noise: None,
                followed: false,
                execution: None,
                messages: None,
                unset_environment: Default::default(),
                transport: TransportSpec::JsonLines,
                program: program.into(),
                arguments: args,
                working_directory: directory.path().into(),
                environment: crate::model::agent_recovery::fresh_native_environment(
                    Provider::Claude,
                    false,
                ),
            };
            let mut adapter = FixtureAdapter { busy };
            let mut initial = adapter.initialize().unwrap();
            let store = crate::chat::runtime::preflight(&spec, &mut initial).unwrap();
            crate::chat::runtime::Handle::start(
                spec,
                Box::new(adapter),
                initial,
                store,
                None,
                |_| {},
            )
            .unwrap()
        };

        let make_session = |id: TerminalId, continuity: NativeContinuity| Session {
            id,
            native_continuity: continuity,
            owned_codex_listener: None,
            terminal: None,
            proof: Some(proof.clone()),
            launch: Launch {
                provider: Provider::Claude,
                session_id: None,
                recipe: LaunchRecipe {
                    program: "claude".into(),
                    arguments: Vec::new(),
                    working_directory: directory.path().into(),
                    environment: BTreeMap::new(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
        };

        let insert_chat =
            |state: &mut HostState, session: Session, handle: crate::chat::runtime::Handle| {
                state.chats.insert(session.id, {
                    let __exec_instance = uuid::Uuid::new_v4();
                    let __session = session;
                    let __handle = handle;
                    let __stream = crate::host::chat::presentation::ChatStream::shared(
                        __handle.clone(),
                        __exec_instance,
                        &__session,
                        BTreeMap::new(),
                        BTreeMap::new(),
                    );
                    super::super::super::chat::Record {
                        console_recipe: None,
                        paired_terminal: None,
                        source_process: None,
                        completion_observed: false,
                        stream: __stream,
                    }
                });
            };

        // 1. A dead/stopped idle chat whose session recorded RetainedClaudeActor
        // continuity and has no live native owner auto-parks cleanly as ProviderEnded.
        let mut state = HostState::new(proof.clone());
        let dead_handle = start_handle("/bin/sh", vec!["-c".into(), "exit 1".into()], false);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !dead_handle.is_completed() {
            assert!(
                Instant::now() < deadline,
                "dead fixture handle did not exit"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            dead_handle.owns_work(),
            "failed exit keeps failure on record"
        );
        let dead_id = TerminalId::new();
        insert_chat(
            &mut state,
            make_session(
                dead_id,
                NativeContinuity::RetainedClaudeActor { protocol: 2 },
            ),
            dead_handle,
        );
        let dead_impact = state.upgrade_impact(Policy::WhenIdle).unwrap();
        assert!(dead_impact.ready(), "{dead_impact:?}");
        assert_eq!(dead_impact.sessions.len(), 1);
        assert_eq!(dead_impact.sessions[0].disposition, Disposition::Resumes);
        assert_eq!(dead_impact.sessions[0].reason, SessionCause::ProviderEnded);

        // 2. A ready idle chat with no recorded resume identity is classified as
        // parkable idle (not an unoverridable hard block).
        let mut state = HostState::new(proof.clone());
        let idle_handle = start_handle("/bin/cat", Vec::new(), false);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !idle_handle.update_activity().1 {
            assert!(
                Instant::now() < deadline,
                "idle fixture handle never became ready"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let idle_id = TerminalId::new();
        insert_chat(
            &mut state,
            make_session(idle_id, NativeContinuity::ReconnectOnly),
            idle_handle.clone(),
        );
        let idle_impact = state.upgrade_impact(Policy::WhenIdle).unwrap();
        assert_eq!(idle_impact.sessions.len(), 1);
        assert_eq!(idle_impact.sessions[0].disposition, Disposition::Blocked);
        assert!(
            idle_impact.sessions[0].is_parkable_idle(),
            "idle broken/unrecorded chat must be parkable: {:?}",
            idle_impact.sessions[0].reason
        );
        assert!(idle_impact.parkable_idle_only());
        assert_eq!(
            idle_impact.park_idle_action_label().as_deref(),
            Some("Update anyway (park 1 idle chat)")
        );

        // 3. The same chat with a claimed queued delivery in flight MUST NOT be
        // parkable idle.
        let queued_impact = state
            .upgrade_impact_with_agent_work(
                Policy::WhenIdle,
                &BTreeSet::from([idle_id]),
                &BTreeMap::new(),
                &BTreeSet::new(),
                &BTreeMap::new(),
            )
            .unwrap();
        assert_eq!(queued_impact.sessions[0].disposition, Disposition::Blocked);
        assert!(
            !queued_impact.sessions[0].is_parkable_idle(),
            "queued delivery must stay protected: {:?}",
            queued_impact.sessions[0].reason
        );
        assert!(!queued_impact.parkable_idle_only());
        let _ = idle_handle.close();

        // 4. An active/busy chat with no recorded resume identity MUST stay
        // strictly protected (never parkable idle).
        let mut state = HostState::new(proof.clone());
        let busy_handle = start_handle("/bin/cat", Vec::new(), true);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !busy_handle.update_activity().0 {
            assert!(
                Instant::now() < deadline,
                "busy fixture handle never became busy"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let busy_id = TerminalId::new();
        insert_chat(
            &mut state,
            make_session(busy_id, NativeContinuity::ReconnectOnly),
            busy_handle.clone(),
        );
        let busy_impact = state.upgrade_impact(Policy::WhenIdle).unwrap();
        assert_eq!(busy_impact.sessions[0].disposition, Disposition::Blocked);
        assert!(
            !busy_impact.sessions[0].is_parkable_idle(),
            "busy chat must stay strictly protected: {:?}",
            busy_impact.sessions[0].reason
        );
        assert!(!busy_impact.parkable_idle_only());
        let _ = busy_handle.close();
    }
}
