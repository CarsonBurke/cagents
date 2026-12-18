//! Resident actors, in-flight starts and retained startup custody share one budget.
use super::*;

pub(in crate::host) mod provider_retirement;

/// An explicit Close's claim on removing its pane: the source its teardown
/// fences, and that source as its actor now holds it, which is what the pane
/// names once the provider has named a new conversation.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::host) struct CloseRemoval {
    pub(in crate::host) source: Session,
    pub(in crate::host) current: Session,
}

/// Whether a resident can hold provider work, and so a capacity slot. A
/// read-only history reader pages saved data with no provider process and
/// never owns work; counting it would let paused or saved panes, which cost
/// a transcript page, refuse a chat that would run. Nor does a writer whose
/// provider has ended and left nothing unsettled: its pane resumes through
/// an ordinary admission.
fn holds_slot(state: &HostState, record: &Record) -> bool {
    !record.handle.is_read_only_history()
        && (!record.handle.is_completed()
            || (record.handle.owns_work() && !state.automation_chat_stopped(record)))
}

pub(super) fn holding(state: &HostState, id: &TerminalId) -> bool {
    state
        .chats
        .get(id)
        .is_some_and(|record| holds_slot(state, record))
}

/// Residents that hold a slot.
fn holders(state: &HostState) -> usize {
    state
        .chats
        .values()
        .filter(|record| holds_slot(state, record))
        .count()
}

/// Distinct slots in use: residents that can hold provider work, plus each
/// start, close or startup custody not already counted through its resident.
/// A start that replaces a history reader counts, since it will run.
/// Closing, releasing or installing a history reader briefly counts too:
/// those fences share the same `chat_spawning` accounting as writer starts.
pub(in crate::host) fn usage(state: &HostState) -> usize {
    holders(state)
        + state
            .chat_spawning
            .keys()
            .filter(|id| !holding(state, id))
            .count()
        + state
            .native_actor_startups
            .keys()
            .filter(|id| !holding(state, id) && !state.chat_spawning.contains_key(id))
            .count()
}

fn pending(state: &HostState) -> usize {
    state.chat_spawning.len()
        + state
            .native_actor_startups
            .keys()
            .filter(|id| !state.chat_spawning.contains_key(id))
            .count()
}

/// How many slots the refusal suggests adding when it names the setting.
const SUGGESTED_INCREASE: usize = 32;

pub(super) fn require_available(state: &HostState) -> Result<(), ProtocolError> {
    let used = usage(state);
    if used >= state.native_chat_capacity {
        return Err(ProtocolError::new(
            ProtocolErrorCode::ChatCapacity,
            refusal(used, pending(state), state.native_chat_capacity),
            true,
        ));
    }
    Ok(())
}

/// A headline the person can act on, then the detail a reader of Details or
/// the CLI needs: what counts, and how to allow more.
fn refusal(used: usize, starting: usize, limit: usize) -> String {
    let running = match used {
        1 => "1 chat is open".to_owned(),
        n => format!("{n} chats are open"),
    };
    let starting = match starting {
        0 => String::new(),
        n => format!(" ({n} of them starting)"),
    };
    let maximum = crate::native_chat_capacity::MAX_LIMIT as usize;
    let more = if limit < maximum {
        let suggested = (used.max(limit) + SUGGESTED_INCREASE).min(maximum);
        format!(" To allow more at once, run `cagents chat capacity set {suggested}`.")
    } else {
        String::new()
    };
    format!(
        "No room for another chat: {running}{starting}, and the limit is {limit}.\n\n\
         Close a chat you have finished with, then try again; `cagents chat capacity` lists \
         the open ones. None of them could be stopped to make room: only a finished Claude \
         chat that no window shows and that has nothing left running or scheduled can be. \
         Chats that only show saved history don't count.{more}"
    )
}

#[cfg(test)]
pub(super) mod outdated_test_override {
    use super::TerminalId;
    use std::{collections::BTreeMap, sync::Mutex};

    #[derive(Clone, Copy)]
    struct Flags {
        legacy_stop: bool,
    }

    static OVERRIDE: Mutex<BTreeMap<TerminalId, Flags>> = Mutex::new(BTreeMap::new());

    pub(super) struct Guard(TerminalId);

    impl Drop for Guard {
        fn drop(&mut self) {
            OVERRIDE
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&self.0);
        }
    }

    pub(super) fn mark(id: TerminalId) -> Guard {
        OVERRIDE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, Flags { legacy_stop: false });
        Guard(id)
    }

    pub(super) fn mark_legacy(id: TerminalId) -> Guard {
        OVERRIDE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, Flags { legacy_stop: true });
        Guard(id)
    }

    pub(super) fn is_marked(id: TerminalId) -> bool {
        OVERRIDE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&id)
    }

    pub(super) fn forces_legacy_stop(id: TerminalId) -> bool {
        OVERRIDE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id)
            .is_some_and(|flags| flags.legacy_stop)
    }
}

fn is_outdated_record(record: &crate::daemon::holder_registry::Record) -> bool {
    let current = crate::version();
    if let Some(product) = current.strip_suffix("+unstamped") {
        // Lib test binaries do not call `stamp_version!` while the real
        // helper executable they spawn does. Compare by product version
        // (and required capabilities) so current-build helpers spawned by
        // tests are not treated as outdated.
        return record.build.as_ref().is_none_or(|build| {
            let helper_product = build
                .version
                .split_once('+')
                .map_or(build.version.as_str(), |(version, _)| version);
            helper_product != product
                || (record.kind == crate::daemon::holder_registry::Kind::Native
                    && !build
                        .capabilities
                        .iter()
                        .any(|capability| capability == "event-driven-orphan-reaping"))
        });
    }
    record.is_outdated()
}

/// Whether `identity` belongs to an outdated retained actor helper whose build
/// differs from the running daemon.
pub(super) fn is_outdated_identity(
    id: TerminalId,
    identity: &chat::runtime::ActorIdentity,
) -> bool {
    #[cfg(test)]
    if outdated_test_override::is_marked(id) {
        return true;
    }
    #[cfg(not(test))]
    let _ = id;
    is_outdated_record(&identity.record)
}

/// Whether any interactive UI client (as opposed to the daemon's own
/// `EXECUTION_CLIENT` sentinel) is currently subscribed to `record`.
pub(super) fn has_ui_subscribers(record: &Record) -> bool {
    record
        .subscribers
        .keys()
        .any(|&client| client != super::super::agent_execution::EXECUTION_CLIENT)
}

/// Whether `record` is hosted by an outdated retained actor helper whose
/// build differs from the running daemon.
pub(super) fn is_outdated_actor(record: &Record) -> bool {
    matches!(
        record.handle.native_continuity(),
        chat::NativeContinuity::RetainedClaudeActor { .. }
    ) && record
        .handle
        .actor_identity()
        .is_some_and(|identity| is_outdated_identity(record.session.id, &identity))
}

fn background_tasks_clear(outdated: bool, background_tasks: Option<usize>) -> bool {
    if outdated {
        // Older retained helpers (such as 0.2.9) predate reporting live
        // background tasks and report `None`. Preserve any helper that
        // explicitly reports a non-zero count.
        background_tasks.is_none_or(|tasks| tasks == 0)
    } else {
        background_tasks == Some(0)
    }
}

/// A chat whose provider [`make_room`] may stop: a retained Claude actor,
/// which resumes in place, that has finished a turn and has nothing under
/// way, which no window shows (or an idle outdated-version actor with a
/// confirmed resumable conversation), and which no transition holds.
struct Spare {
    id: TerminalId,
    handle: Handle,
    /// Hosted by an outdated helper version that should rotate off first.
    outdated: bool,
    /// Shown in a window right now.
    visible: bool,
    /// A window keeps it in a background tab.
    open: bool,
    finished_at: u64,
    /// Its agent, whose starts [`stop_spare`] excludes while it stops.
    agent: Option<crate::model::AgentId>,
}

fn spare(state: &HostState, id: TerminalId, record: &Record) -> Option<Spare> {
    let handle = &record.handle;
    let outdated = is_outdated_actor(record);
    let visible = record.subscribers.values().any(|&visible| visible);
    if !matches!(
        handle.native_continuity(),
        chat::NativeContinuity::RetainedClaudeActor { .. }
    ) || handle.actor_identity().is_none()
        || !can_stop(state, id, record)
        || (!outdated && visible)
        || (outdated && (handle.confirmed_session_id().is_none() || handle.failure().is_some()))
    {
        return None;
    }
    let finished_at = if outdated {
        handle.finished_at().unwrap_or(0)
    } else {
        handle.finished_at()?
    };
    Some(Spare {
        id,
        handle: handle.clone(),
        outdated,
        visible,
        open: !record.subscribers.is_empty(),
        finished_at,
        agent: None,
    })
}

fn can_stop(state: &HostState, id: TerminalId, record: &Record) -> bool {
    let handle = &record.handle;
    let outdated = is_outdated_actor(record);
    let tasks_clear = background_tasks_clear(outdated, handle.background_tasks());
    let no_live_terminal = if outdated {
        record
            .session
            .terminal
            .as_ref()
            .is_none_or(|terminal| !state.terminals.contains_key(&terminal.id))
    } else {
        record.session.terminal.is_none()
    };
    let settled = !handle.is_close_only()
        && holds_slot(state, record)
        && !handle.is_completed()
        && handle.takes_courier()
        && handle.update_activity() == (false, true)
        && handle.background_subagents().is_empty()
        && tasks_clear
        // A job or wakeup the provider scheduled runs only while it does.
        && handle
            .schedule_pending_until()
            .is_none_or(|until| until <= crate::chat::now_ms().unwrap_or_default());
    let untouched = !record.returning_terminal
        && record.paired_terminal.is_none()
        && no_live_terminal
        && !state.chat_spawning.contains_key(&id)
        && !state.native_actor_startups.contains_key(&id)
        && !state.native_closing.contains_key(&id)
        && !state.chat_handoffs.contains_key(&id)
        && !state.chat_close_reservations.contains_key(&id);
    settled && untouched
}

/// `id`'s agent, if any, when stopping it holds up nothing the daemon owes
/// it; `Err` when it is an automation's, its agent has a run or launch
/// unfinished, a message waits for it, or the registry can't say.
pub(in crate::host) fn owes_nothing(
    registry: &super::super::model::Registry,
    id: TerminalId,
    waiting: &std::collections::BTreeSet<crate::agent_execution::Lineage>,
) -> Result<Option<crate::model::AgentId>, ()> {
    let owed = |error: String| {
        tracing::debug!(chat = %id, %error, "kept a chat that may owe work");
    };
    let lineage = registry
        .session_lineage(id)
        .map_err(owed)?
        .unwrap_or(crate::agent_execution::Lineage(id));
    if waiting.contains(&lineage) || registry.exact_feedback_waits(lineage, id).map_err(owed)? {
        return Err(());
    }
    let Some(agent) = registry.agent_for_session(id).map_err(owed)? else {
        return Ok(None);
    };
    let busy = matches!(
        agent.origin,
        crate::agent_execution::Origin::Automation { .. }
    ) || !registry
        .unfinished_agent_runs(agent.id)
        .map_err(owed)?
        .is_empty()
        || registry
            .pending_agent_launch(agent.id)
            .map_err(owed)?
            .is_some();
    if busy { Err(()) } else { Ok(Some(agent.id)) }
}

/// Frees one slot of a full daemon for a chat that needs it, and only then:
/// never on a timer. It stops the provider of the chat that finished longest
/// ago among those nobody is looking at and that have nothing under way,
/// preferring one no window has open. The conversation stays resident and
/// its pane resumes it in place, so only a process ends; what that process
/// leaves running is decided as closing the chat would. Chats the daemon
/// owes work, such as an automation's or one with a message waiting, are
/// left alone. Returns whether a slot was freed.
fn make_room(host: &SharedHost) -> bool {
    let (mut spares, registry) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down || usage(&state) < state.native_chat_capacity {
            return false;
        }
        let spares: Vec<_> = state
            .chats
            .iter()
            .filter_map(|(&id, record)| spare(&state, id, record))
            .collect();
        (spares, state.services.execution_registry())
    };
    if spares.is_empty() {
        return false;
    }
    if let Some(registry) = registry {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let Ok(waiting) = registry.pending_message_lineages() else {
            return false;
        };
        spares.retain_mut(|spare| match owes_nothing(&registry, spare.id, &waiting) {
            Ok(agent) => {
                spare.agent = agent;
                true
            }
            Err(()) => false,
        });
    }
    spares.sort_by_key(|spare| {
        (
            !spare.outdated,
            spare.visible,
            spare.open,
            spare.finished_at,
        )
    });
    spares.into_iter().any(|spare| stop_spare(host, spare))
}

/// Stops one candidate under a teardown fence, after checking again that it
/// is the same attachment, still qualifies and still owes nothing. Its
/// agent's start gate keeps a prompt from being sent to it meanwhile; one
/// already starting is left alone rather than waited for, since its start
/// may itself be making room. The actor refuses unless it is idle at the
/// generation read here.
fn stop_spare(host: &SharedHost, candidate: Spare) -> bool {
    let gate = candidate
        .agent
        .map(|agent| super::super::agent_execution::start_gate(host, agent));
    let _starts = match &gate {
        Some(gate) => match gate.try_lock() {
            Ok(guard) => Some(guard),
            Err(_) => return false,
        },
        None => None,
    };
    let generation = candidate.handle.resident_generation();
    let (fence, registry) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = state.chats.get(&candidate.id) else {
            return false;
        };
        if !record.handle.same_attachment(&candidate.handle)
            || spare(&state, candidate.id, record).is_none()
        {
            return false;
        }
        let source = record.session.clone();
        let registry = state.services.execution_registry();
        match Reservation::closing(host, &mut state, &source) {
            Ok(fence) => (fence, registry),
            Err(_) => return false,
        }
    };
    if let Some(registry) = registry {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let Ok(waiting) = registry.pending_message_lineages() else {
            return false;
        };
        if owes_nothing(&registry, candidate.id, &waiting) != Ok(candidate.agent) {
            return false;
        }
    }
    let detached = super::super::agent_execution::detached_work_on_close(host, candidate.id);
    let stopping = match super::super::state::DeliberateClose::record(
        host,
        candidate.id,
        crate::upgrade::handoff::CloseReason::CapacityLimit,
    ) {
        Ok(stopping) => stopping,
        Err(error) => {
            tracing::warn!(chat = %candidate.id, %error, "an idle chat stays until its stop can be recorded");
            return false;
        }
    };
    let stopped = candidate.handle.try_stop_if_idle(generation, detached);
    drop(stopping);
    match stopped {
        Ok(true) => {
            if candidate.outdated
                && let Err(error) = retained_actor::finish_outdated_exited_attachment(
                    host,
                    candidate.id,
                    &candidate.handle,
                    &fence,
                    detached,
                )
            {
                tracing::debug!(
                    chat = %candidate.id,
                    %error,
                    "stopped outdated provider to make room; helper retirement will retry"
                );
            }
            tracing::info!(chat = %candidate.id, "stopped an idle chat's provider to make room");
            true
        }
        Ok(false) => false,
        Err(error) => {
            tracing::debug!(chat = %candidate.id, %error, "could not stop an idle chat to make room");
            false
        }
    }
}

/// An exact descriptor is the reservation token. Other transitions cannot
/// replace it while it is present; cleanup never removes a successor token.
pub(super) struct Reservation {
    host: SharedHost,
    source: Session,
    transcript_handoff: bool,
}

impl Reservation {
    /// Fence teardown through durable retirement, including the interval after
    /// its resident record is removed and before its old authority is retired.
    pub(super) fn closing(
        host: &SharedHost,
        state: &mut HostState,
        source: &Session,
    ) -> Result<Self, ProtocolError> {
        if state.chat_spawning.contains_key(&source.id) {
            return Err(error("Chat is already starting or closing"));
        }
        state.chat_spawning.insert(source.id, source.clone());
        state.inventory_changed();
        Ok(Self {
            host: host.clone(),
            source: source.clone(),
            transcript_handoff: false,
        })
    }

    /// Explicit pane Close may publish its removal while teardown runs.
    /// Other users of the teardown fence, such as recovery and conversion,
    /// retain their ordinary transition fence against pane removal.
    /// `current` is `source` as its actor now holds it
    /// ([`Record::current_session`]).
    pub(super) fn removing(
        host: &SharedHost,
        state: &mut HostState,
        source: &Session,
        current: Session,
    ) -> Result<Self, ProtocolError> {
        let reservation = Self::closing(host, state, source)?;
        state.chat_close_reservations.insert(
            source.id,
            CloseRemoval {
                source: source.clone(),
                current,
            },
        );
        Ok(reservation)
    }

    pub(super) fn holds(&self, state: &HostState, id: TerminalId) -> bool {
        self.source.id == id && state.chat_spawning.get(&id) == Some(&self.source)
    }

    #[cfg(test)]
    pub(super) fn new(host: &SharedHost, source: &Session) -> Result<Option<Self>, ProtocolError> {
        Self::new_with_source(host, source, None, None, None)
    }

    /// A full daemon first makes room by stopping a finished chat nobody is
    /// looking at (see [`make_room`]), then admits again under every fence.
    pub(super) fn new_with_source(
        host: &SharedHost,
        source: &Session,
        terminal_proof: Option<&HostSessionProof>,
        retrying: Option<&retained_actor::Startup>,
        replacing: Option<&CloseTarget>,
    ) -> Result<Option<Self>, ProtocolError> {
        match Self::admit(host, source, terminal_proof, true, retrying, replacing) {
            Err(refused) if refused.code == ProtocolErrorCode::ChatCapacity && make_room(host) => {
                Self::admit(host, source, terminal_proof, true, retrying, replacing)
            }
            admitted => admitted,
        }
    }

    /// Admits a read-only history reader, which holds no slot once
    /// installed. A distinct reader can show saved history while that
    /// conversation's writer still owns its work.
    pub(super) fn for_history(
        host: &SharedHost,
        source: &Session,
    ) -> Result<Option<Self>, ProtocolError> {
        Self::admit(host, source, None, false, None, None)
    }

    fn admit(
        host: &SharedHost,
        source: &Session,
        terminal_proof: Option<&HostSessionProof>,
        needs_slot: bool,
        retrying: Option<&retained_actor::Startup>,
        replacing: Option<&CloseTarget>,
    ) -> Result<Option<Self>, ProtocolError> {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down {
            return Err(retryable_unavailable("Daemon is shutting down"));
        }
        if let Some(pending) = state.chat_spawning.get(&source.id) {
            if pending.launch != source.launch {
                return Err(error("Pending chat has a different exact launch"));
            }
            return Err(retryable_unavailable("Chat is already starting or closing"));
        }
        if state.native_closing.contains_key(&source.id) {
            return Err(retryable_unavailable("Chat is already starting or closing"));
        }
        if let Some(retrying) = retrying
            && !state
                .native_actor_startups
                .get(&source.id)
                .is_some_and(|pending| pending.same_launch(retrying))
        {
            return Err(retryable_unavailable(
                "The failed startup changed before retry could reserve it",
            ));
        }
        if retained_actor::local_startup_conflicts(&state, source, retrying) {
            return Err(retryable_unavailable(
                "The provider's startup cleanup is still unconfirmed",
            ));
        }
        if let Some(record) = state.chats.get(&source.id) {
            // An exact live Codex terminal pair is an attachment, not admission.
            // Authenticate it before allowing the existing fast path to run.
            let paired = (terminal_proof.is_some() || source.owns_codex_listener())
                && record.handle.owns_work()
                && source.launch.provider == Provider::Codex
                && record.session.launch.provider == Provider::Codex
                && record.handle.session_id() == source.launch.session_id
                && record.session.terminal.as_ref().is_some_and(|terminal| {
                    source.terminal.as_ref().is_some_and(|source| {
                        terminal.id == source.id && terminal.launch == source.launch
                    }) && state
                        .terminals
                        .get(&terminal.id)
                        .is_some_and(|live| live.session.launch == terminal.launch)
                });
            // Older source-based callers may omit terminal metadata. The
            // second attachment path resolves their exact proven live worker
            // before checking the conversation; preserve that path without
            // treating an arbitrary live chat as recoverable.
            let resolving_pair = terminal_proof.is_some()
                && source.launch.provider == Provider::Codex
                && record.session.launch.provider == Provider::Codex
                && record.session.terminal.as_ref().is_some_and(|terminal| {
                    terminal.id == source.id
                        && state.terminals.get(&terminal.id).is_some_and(|live| {
                            live.session.launch == terminal.launch
                                && record
                                    .paired_terminal
                                    .as_ref()
                                    .is_some_and(|paired| paired.same_worker(&live.handle))
                        })
                });
            if paired || resolving_pair {
                validate_proof(terminal_proof.or(source.proof.as_ref()), state.proof())?;
                return Ok(None);
            }
            if record.returning_terminal
                || (record.handle.owns_work()
                    && !replacing.is_some_and(|owner| owner.replaces_completed(record)))
            {
                if record.session.launch.provider != source.launch.provider
                    || record.session.launch.recipe != source.launch.recipe
                    || record.handle.session_id() != source.launch.session_id
                {
                    return Err(error("Existing chat has a different exact launch"));
                }
                return Err(retryable_unavailable(
                    "Chat already owns work or a pending handoff; attach to its existing view",
                ));
            }
            validate_proof(source.proof.as_ref(), state.proof())?;
            if record.session.launch.provider != source.launch.provider
                || record.session.launch.recipe != source.launch.recipe
                || record.handle.session_id() != source.launch.session_id
            {
                return Err(error(
                    "Explicit recovery must retain the exact closed chat identity",
                ));
            }
        }
        if let Some(receipt) = state.chat_handoffs.get(&source.id) {
            receipt.validate_source(source)?;
            return Err(retryable_unavailable(
                "This chat already returned to terminal; complete its handoff",
            ));
        }
        // A saved History reader never writes to the conversation. Its
        // allocation still has to be distinct from any active writer.
        if needs_slot
            && state.chats.values().any(|record| {
                let mut launch = record.session.launch.clone();
                launch.session_id = record.handle.session_id();
                record.handle.owns_work()
                    && same_conversation(&launch, &source.launch)
                    && !replacing.is_some_and(|owner| owner.replaces_completed(record))
            })
        {
            return Err(retryable_unavailable(
                "This exact conversation already owns work; attach to its existing chat",
            ));
        }
        if state
            .chat_spawning
            .values()
            .any(|pending| same_conversation(&pending.launch, &source.launch))
        {
            return Err(retryable_unavailable(
                "This exact conversation is already starting",
            ));
        }
        // A resident that already holds a slot keeps it for its own
        // recovery; replacing a history reader with a writer needs one.
        if needs_slot && retrying.is_none() && !holding(&state, &source.id) {
            require_available(&state)?;
        }
        state.chat_spawning.insert(source.id, source.clone());
        let transcript_handoff = terminal_proof.is_some()
            && matches!(
                source.launch.provider,
                Provider::Claude | Provider::Antigravity
            );
        if transcript_handoff {
            state.transcript_handoffs += 1;
        }
        state.inventory_changed();
        Ok(Some(Self {
            host: host.clone(),
            source: source.clone(),
            transcript_handoff,
        }))
    }

    pub(super) fn install(
        admission: &mut Option<Self>,
        host: &SharedHost,
        state: &mut HostState,
        source: &Session,
    ) -> Result<(), ProtocolError> {
        if let Some(admission) = admission.as_ref()
            && state.chat_spawning.get(&admission.source.id) != Some(&admission.source)
        {
            return Err(error("Native chat admission reservation changed"));
        }
        // Installation may retarget an admission. It is no longer evidence
        // that only the original source's explicit Close is in flight.
        if let Some(admission) = admission.as_ref()
            && state
                .chat_close_reservations
                .get(&admission.source.id)
                .is_some_and(|removal| removal.source == admission.source)
        {
            state.chat_close_reservations.remove(&admission.source.id);
        }
        state.chat_spawning.insert(source.id, source.clone());
        if let Some(admission) = admission {
            if std::mem::take(&mut admission.transcript_handoff) {
                state.transcript_handoffs -= 1;
            }
            admission.source = source.clone();
        } else {
            *admission = Some(Self {
                host: host.clone(),
                source: source.clone(),
                transcript_handoff: false,
            });
        }
        Ok(())
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut state = self.host.lock().unwrap_or_else(|p| p.into_inner());
        if self.transcript_handoff {
            state.transcript_handoffs -= 1;
        }
        if state
            .chat_close_reservations
            .get(&self.source.id)
            .is_some_and(|removal| removal.source == self.source)
        {
            state.chat_close_reservations.remove(&self.source.id);
        }
        if state.clear_chat_reservation(&self.source) {
            state.inventory_changed();
            crate::daemon::wake();
        }
    }
}

pub(in crate::host) fn status(host: &SharedHost) -> crate::terminal_ipc::ChatCapacity {
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    status_from_state(&state)
}

pub(super) fn status_from_state(state: &HostState) -> crate::terminal_ipc::ChatCapacity {
    crate::terminal_ipc::ChatCapacity {
        resident: holders(state) as u32,
        spawning: pending(state) as u32,
        limit: state.native_chat_capacity as u32,
        used: usage(state) as u32,
        residents: state
            .chats
            .iter()
            .take(4096)
            .map(|(&id, record)| crate::terminal_ipc::ChatCapacityResident {
                chat_id: id,
                provider: record.session.launch.provider,
                status: if state.chat_spawning.contains_key(&id) {
                    "starting".into()
                } else if record.handle.is_read_only_history() {
                    "saved history only (no slot)".into()
                } else if !holds_slot(state, record) {
                    "stopped (no slot)".into()
                } else if record.handle.is_completed() {
                    "closed".into()
                } else {
                    format!("{:?}", record.handle.activity())
                },
                release_blocked: if record.handle.owns_work()
                    && !state.automation_chat_stopped(record)
                {
                    Some("Actor owns live or unconfirmed provider work".into())
                } else if !record.subscribers.is_empty() {
                    Some("A client is attached".into())
                } else if !record.handle.is_read_only_history() && !record.handle.is_completed() {
                    Some("Writer teardown is unconfirmed".into())
                } else if state.chat_spawning.contains_key(&id)
                    || state.native_closing.contains_key(&id)
                    || state.chat_handoffs.contains_key(&id)
                    || record.returning_terminal
                {
                    Some("Ownership transition is pending".into())
                } else if record.paired_terminal.is_some() || record.session.terminal.is_some() {
                    Some("Paired terminal ownership remains".into())
                } else {
                    None
                },
            })
            .collect(),
        omitted_residents: state.chats.len().saturating_sub(4096) as u32,
    }
}

fn inspected_record(
    state: &HostState,
    id: TerminalId,
) -> Result<(crate::terminal_ipc::ChatReleaseInspection, Handle, Session), ProtocolError> {
    let record = state
        .chats
        .get(&id)
        .ok_or_else(|| unavailable("Native chat is no longer resident"))?;
    // Retained actors are never eligible for resident eviction. Inspect only
    // cached identity metadata while holding HostState, without a helper RPC.
    if record.handle.actor_identity().is_some() {
        let session = record.current_session();
        return Ok((crate::terminal_ipc::ChatReleaseInspection {
            proof: crate::terminal_ipc::ChatReleaseProof {
                session,
                generation: record.handle.resident_generation(),
                execution_instance: record.execution_instance,
            },
            release_blocked: Some("The actor retains native provider ownership; use its authenticated close operation".into()),
        }, record.handle.clone(), record.session.clone()));
    }
    let ServerResponse::ChatAttached { session, snapshot } =
        session_snapshot(&record.session, &record.handle).map_err(unavailable)?
    else {
        unreachable!()
    };
    let blocked = if state.shutting_down {
        Some("Daemon is shutting down")
    } else if state.chat_spawning.contains_key(&id)
        || state.native_closing.contains_key(&id)
        || state.native_actor_startups.contains_key(&id)
        || state.chat_handoffs.contains_key(&id)
        || record.returning_terminal
    {
        Some("A native ownership transition is pending")
    } else if record.handle.owns_work() {
        Some(
            "The actor is live or still owns unconfirmed backend work; idle does not authorize release",
        )
    } else if !record.subscribers.is_empty() {
        Some("A client is attached; detach its view before releasing the resident actor")
    } else if history_resolution_pending(state, record) {
        Some("A client is resolving this history for attachment")
    } else if record.paired_terminal.is_some() || session.terminal.is_some() {
        Some("The actor retains a paired terminal")
    } else if !matches!(
        session.native_continuity,
        chat::NativeContinuity::ReconnectOnly
    ) || session.owned_codex_listener.is_some()
    {
        Some("The actor retains native provider ownership; use its authenticated close operation")
    } else if snapshot.busy
        || snapshot.waiting
        || !snapshot.requests.is_empty()
        || !record.handle.background_subagents().is_empty()
    {
        Some("The actor still reports pending or delegated work")
    } else if !snapshot.subagents.is_empty() {
        Some("Child transcript preservation is not yet verified; its resident history is preserved")
    } else if !record.handle.is_read_only_history() && !record.handle.is_completed() {
        Some("The writer has not finished provider teardown")
    } else if !snapshot.exited
        || (record.handle.is_read_only_history() && snapshot.read_only_reason.is_none())
    {
        Some("The history reader or completed writer has not settled")
    } else if session.launch.session_id.is_none() && !record.handle.is_read_only_history() {
        Some("The provider conversation identity is unconfirmed")
    } else {
        None
    };
    Ok((
        crate::terminal_ipc::ChatReleaseInspection {
            proof: crate::terminal_ipc::ChatReleaseProof {
                session,
                generation: snapshot.generation,
                execution_instance: record.execution_instance,
            },
            release_blocked: blocked.map(str::to_owned),
        },
        record.handle.clone(),
        record.session.clone(),
    ))
}

pub(super) fn history_resolution_pending(state: &HostState, record: &Record) -> bool {
    let now = Instant::now();
    record.handle.is_read_only_history()
        && state
            .chat_resolutions
            .values()
            .any(|attempt| attempt.pins_history(record.session.id, record.execution_instance, now))
}

fn release_kind(handle: &Handle) -> super::super::model::ResidentRelease {
    if handle.is_read_only_history() {
        super::super::model::ResidentRelease::ReadOnlyHistory
    } else {
        super::super::model::ResidentRelease::CompletedWriter
    }
}

pub(in crate::host) fn inspect(
    host: &SharedHost,
    id: TerminalId,
) -> Result<crate::terminal_ipc::ChatReleaseInspection, ProtocolError> {
    let (mut inspection, handle, source) =
        inspected_record(&host.lock().unwrap_or_else(|p| p.into_inner()), id)?;
    if inspection.release_blocked.is_some() {
        return Ok(inspection);
    }
    super::super::account_lifecycle::ensure_idle(host)?;
    // A writer's own delegation capability is separate from managed work.
    let ownership = super::super::agent_execution::registry(host).and_then(|registry| {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .inspect_resident_release(
                &crate::agent_execution::HostedSession::Chat(source),
                release_kind(&handle),
            )
    });
    if let Err(error) = ownership {
        inspection.release_blocked = Some(format!("Cannot verify managed ownership: {error}"));
        return Ok(inspection);
    }
    if inspection.release_blocked.is_none() {
        let reload = reload_history(host, &inspection.proof.session, &handle)
            .and_then(|reloaded| if handle.history_is_covered_by(&reloaded)? {
                Ok(())
            } else {
                Err("The reloaded provider history does not cover all resident transcript data; older cached pages or changed history remain protected".into())
            });
        if let Err(error) = reload {
            inspection.release_blocked =
                Some(format!("Saved provider history is not verified: {error}"));
        }
    }
    Ok(inspection)
}

fn reload_history(
    host: &SharedHost,
    session: &Session,
    handle: &Handle,
) -> Result<chat::runtime::Store, String> {
    if handle.is_read_only_history()
        && let Some(store) = super::floor_history::reload(host, session)?
    {
        return Ok(store);
    }
    if session.launch.session_id.is_none() {
        return Err("The provider conversation identity is unconfirmed".into());
    }
    let (mut spec, _, mut initial) = load_history(session)?;
    spec.messages = crate::host::agent_execution::mailbox::recognizer(host, session.id);
    chat::runtime::preflight(&spec, &mut initial)
}

type LoadedHistory = (
    chat::protocol::ProcessSpec,
    Box<dyn chat::protocol::Adapter>,
    chat::protocol::Step,
);

fn load_history(session: &Session) -> Result<LoadedHistory, String> {
    load_history_for_start(session).map_err(|error| error.to_string())
}

fn load_history_for_start(session: &Session) -> Result<LoadedHistory, chat::protocol::SetupError> {
    require_history_owner_stopped(session)?;
    load_history_adapter(chat::protocol::create_history_for_start(&session.launch)?)
}

fn load_automation_history(
    registry: &super::super::agent_execution::SharedRegistry,
    session: &Session,
) -> Result<LoadedHistory, chat::protocol::SetupError> {
    require_history_owner_stopped(session)?;
    if !session.launch.provider.keeps_history_by_session_id() {
        let saved = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_transcript(session)
            .map_err(chat::protocol::SetupError::Unavailable)?
            .ok_or_else(|| {
                chat::protocol::SetupError::Unavailable(
                    "This automation run's transcript is no longer saved.".into(),
                )
            })?;
        return Ok(super::floor_history::saved_projection(&saved, session));
    }
    load_history_adapter(chat::protocol::create_automation_history_for_start(
        &session.launch,
    )?)
}

fn require_history_owner_stopped(session: &Session) -> Result<(), chat::protocol::SetupError> {
    if has_native_owner(session).map_err(|error| {
        if error.retryable {
            chat::protocol::SetupError::Unavailable(error.message)
        } else {
            chat::protocol::SetupError::Invalid(error.message)
        }
    })? {
        return Err(chat::protocol::SetupError::Unavailable(
            "An authenticated native provider owner remains".into(),
        ));
    }
    Ok(())
}

fn load_history_adapter(
    (spec, mut adapter): (
        chat::protocol::ProcessSpec,
        Box<dyn chat::protocol::Adapter>,
    ),
) -> Result<LoadedHistory, chat::protocol::SetupError> {
    if !matches!(spec.transport, chat::protocol::TransportSpec::History) {
        return Err(
            "The saved conversation cannot currently be reopened as read-only history".into(),
        );
    }
    let initial = adapter.initialize_for_start()?;
    if !initial.writes.is_empty() {
        return Err("History reload attempted a provider write".into());
    }
    if initial
        .events
        .iter()
        .any(|event| matches!(event, chat::Event::HistoryError(_)))
    {
        return Err(chat::protocol::SetupError::Unavailable(
            "Provider history could not be reloaded".into(),
        ));
    }
    Ok((spec, adapter, initial))
}

fn require_unmanaged_for_start(
    host: &SharedHost,
    id: TerminalId,
) -> Result<(), chat::protocol::SetupError> {
    use chat::protocol::SetupError;
    let registry =
        super::super::agent_execution::registry(host).map_err(SetupError::Unavailable)?;
    // The legacy registry lookup exposes operational failures as strings.
    // Preserve Retry until ownership can be read; an actual managed source is
    // a distinct, permanent refusal of this read-only reattachment route.
    let managed = !registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .retained_agent_sources(id)
        .map_err(SetupError::Unavailable)?
        .is_empty();
    if managed {
        return Err(
            "The actor belongs to a managed agent; use its supported owned-agent close operation"
                .into(),
        );
    }
    Ok(())
}

/// A saved read-only descriptor can outlive its resident paging worker. This
/// path never resumes a provider: the constructor must prove History transport
/// again, even if the working directory changes while the request is admitted.
/// Opens a picker selection without any provider execution authority. If the
/// first answer was lost, a retry may reattach only this exact saved reader.
pub(in crate::host) fn open_saved_history(
    host: &SharedHost,
    client: ClientId,
    mut session: Session,
) -> Result<ServerResponse, ProtocolError> {
    if !session.launch.reads_history_once_gone()
        || session.terminal.is_some()
        || session.owned_codex_listener.is_some()
        || session.native_continuity.retains_provider()
    {
        return Err(error(
            "Read-only history must name a saved Claude conversation",
        ));
    }
    let attachment = {
        let mut state = host.lock().unwrap_or_else(|poison| poison.into_inner());
        // The named request already authenticated this daemon. An exact
        // saved transcript can outlive its former daemon; reissue its proof
        // only for this read-only attachment, under the fences below.
        if let Some(proof) = &session.proof
            && let Err(mismatch) = validate_proof(Some(proof), state.proof())
            && !session.is_saved_claude_history()
        {
            return Err(mismatch);
        }
        session.proof = Some(state.proof().clone());
        if state.shutting_down
            || state.chat_spawning.contains_key(&session.id)
            || state.native_closing.contains_key(&session.id)
            || state.chat_handoffs.contains_key(&session.id)
        {
            return Err(retryable_unavailable("The saved history is changing"));
        }
        if let Some(record) = state.chats.get_mut(&session.id) {
            if record.session != session
                || !record.handle.is_read_only_history()
                || record.handle.session_id() != session.launch.session_id
                || record.handle.owns_work()
                || record.returning_terminal
            {
                return Err(error("The exact saved-history reader changed"));
            }
            Some(record.subscribe(client))
        } else {
            None
        }
    };
    if let Some((session, handle, execution)) = attachment {
        return current_session_snapshot(host, session, handle, execution);
    }
    restore_saved_history(host, client, session)
}

pub(super) fn restore_saved_history(
    host: &SharedHost,
    client: ClientId,
    session: Session,
) -> Result<ServerResponse, ProtocolError> {
    {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        validate_proof(session.proof.as_ref(), state.proof())?;
    }
    if session.terminal.is_some()
        || session.owned_codex_listener.is_some()
        || !matches!(
            session.native_continuity,
            chat::NativeContinuity::ReconnectOnly
        )
        || session.launch.provider != Provider::Claude
    {
        return Err(unavailable(
            "Exact native chat not found; only saved read-only history can be reattached without a resident actor",
        ));
    }
    install_saved_history(host, client, session, None)
}

/// Check the stopped process and canonical pane before opening a private
/// history reader. A recognized source must never fall back to writer recovery.
pub(super) fn restore_automation_history(
    host: &SharedHost,
    client: ClientId,
    source: &Session,
) -> Result<Option<ServerResponse>, ProtocolError> {
    let Ok(registry) = super::super::agent_execution::registry(host) else {
        return Ok(None);
    };
    if !registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .stopped_automation_history(source)
        .map_err(retryable_unavailable)?
    {
        return Ok(None);
    }
    let mut session = source.clone();
    session.proof = Some(
        host.lock()
            .unwrap_or_else(|p| p.into_inner())
            .proof()
            .clone(),
    );
    session.native_continuity = chat::NativeContinuity::ReconnectOnly;
    install_saved_history(host, client, session, Some((registry, source))).map(Some)
}

fn install_saved_history(
    host: &SharedHost,
    client: ClientId,
    session: Session,
    automation: Option<(super::super::agent_execution::SharedRegistry, &Session)>,
) -> Result<ServerResponse, ProtocolError> {
    let admission = Reservation::for_history(host, &session)?;
    {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.chats.contains_key(&session.id) {
            return Err(retryable_unavailable(
                "The saved history became resident; retry its normal attach",
            ));
        }
    }
    super::super::account_lifecycle::ensure_idle(host)?;
    let (mut spec, adapter, mut initial) = if let Some((registry, source)) = &automation {
        load_automation_history(registry, source)
    } else {
        require_unmanaged_for_start(host, session.id).map_err(setup_error)?;
        load_history_for_start(&session)
    }
    .map_err(setup_error)?;
    spec.messages = crate::host::agent_execution::mailbox::recognizer(host, session.id);
    let store = chat::runtime::preflight_for_start(&spec, &mut initial).map_err(setup_error)?;
    let environment = spec.environment.clone();
    let weak = Arc::downgrade(host);
    let id = session.id;
    let (ready, initialized) = automation
        .is_some()
        .then(|| std::sync::mpsc::sync_channel(1))
        .unzip();
    let handle = Handle::start_owned(
        spec,
        adapter,
        initial,
        store,
        session.clone(),
        environment,
        None,
        move |update| {
            if matches!(update, Update::Presentation)
                && let Some(ready) = &ready
            {
                let _ = ready.try_send(());
            }
            changed(&weak, id, update);
        },
    )
    .map_err(retryable_unavailable)?;
    let result = (|| {
        // Resolve/Attach must prove a read-only attachment in its first
        // snapshot, before the client accepts a descriptor with a new proof.
        if let Some(initialized) = initialized {
            initialized
                .recv_timeout(Duration::from_secs(5))
                .map_err(|_| retryable_unavailable("The automation history reader is not ready"))?;
        }
        // A move, explicit Close or resumed agent may have changed the
        // durable descriptor while the reader opened its local transcript.
        let saved = match automation.as_ref() {
            Some((registry, source)) => {
                let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
                if !registry
                    .stopped_automation_history(source)
                    .map_err(retryable_unavailable)?
                {
                    return Err(retryable_unavailable(
                        "The stopped automation's pane changed",
                    ));
                }
                Some(registry)
            }
            None => None,
        };
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down
            || state.chats.contains_key(&id)
            || state.chat_spawning.get(&id) != Some(&session)
        {
            Err(retryable_unavailable(
                "Native history ownership changed before installation",
            ))
        } else {
            let observation = Observation {
                after_generation: handle.observe_next_update(),
                ..Observation::default()
            };
            let record = Record {
                execution_instance: uuid::Uuid::new_v4(),
                console_recipe: None,
                paired_terminal: None,
                session,
                handle: handle.clone(),
                source_process: None,
                subscribers: if client == 0 {
                    BTreeMap::new()
                } else {
                    BTreeMap::from([(client, false)])
                },
                observations: if client == 0 {
                    BTreeMap::new()
                } else {
                    BTreeMap::from([(client, observation)])
                },
                completion_observed: false,
                returning_terminal: false,
            };
            let response =
                session_snapshot(&record.session, &record.handle).map_err(retryable_unavailable)?;
            if saved.is_some()
                && !matches!(&response, ServerResponse::ChatAttached { snapshot, .. }
                    if snapshot.exited && snapshot.read_only_reason.is_some())
            {
                return Err(retryable_unavailable(
                    "The automation history reader did not confirm its saved transcript",
                ));
            }
            record
                .handle
                .commit_native_installation()
                .map_err(retryable_unavailable)?;
            state.chats.insert(id, record);
            state.chat_added(id);
            state.inventory_changed();
            Ok(response)
        }
    })();
    if result.is_err() {
        let _ = handle.close();
    }
    drop(admission);
    result
}

/// Reopen saved data across daemon epochs, without upgrading it to execution
/// ownership. The host issues the new proof only after the normal history
/// constructor verifies the exact thread/account and fences native owners and
/// managed agents. The old descriptor remains an exact Resolve alias.
pub(super) fn recover_saved_history(
    host: &SharedHost,
    source: &Session,
) -> Result<(), ProtocolError> {
    if !source.is_saved_claude_history() {
        return Err(unavailable(
            "This saved pane has no supported read-only history route",
        ));
    }
    let mut session = source.clone();
    session.proof = Some(
        host.lock()
            .unwrap_or_else(|p| p.into_inner())
            .proof()
            .clone(),
    );
    restore_saved_history(host, 0, session.clone())?;
    register_saved_history_alias(host, source)
}

/// Classify an already authenticated paging reader for an explicit Retry.
/// This returns its unchanged descriptor, never retirement or launch authority;
/// normal Start repeats the execution/account/admission checks if requested.
pub(super) fn prepare_saved_history(
    host: &SharedHost,
    source: &Session,
) -> Result<Option<Session>, ProtocolError> {
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    let Some(record) = state.chats.get(&source.id) else {
        return Ok(None);
    };
    if !source.is_saved_claude_history() || !record.handle.is_read_only_history() {
        return Ok(None);
    }
    validate_proof(source.proof.as_ref(), state.proof())?;
    if record.session != *source
        || record.handle.session_id() != source.launch.session_id
        || record.handle.owns_work()
    {
        return Err(unavailable(
            "The exact saved-history reader changed; no provider was started",
        ));
    }
    if record.returning_terminal
        || state.shutting_down
        || state.chat_spawning.contains_key(&source.id)
        || state.native_closing.contains_key(&source.id)
        || state.native_actor_startups.contains_key(&source.id)
    {
        return Err(retryable_unavailable(
            "The exact saved-history reader changed; no provider was started",
        ));
    }
    Ok(Some(source.clone()))
}

/// An inactive window may retain a different former proof for this same
/// paging allocation. Admit that alias independently against the complete
/// current reader; an earlier alias cannot authenticate different content.
pub(super) fn register_saved_history_alias(
    host: &SharedHost,
    source: &Session,
) -> Result<(), ProtocolError> {
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    let record = state
        .chats
        .get(&source.id)
        .ok_or_else(|| unavailable("Saved history changed during recovery"))?;
    if !source.is_saved_claude_history()
        || !record.handle.is_read_only_history()
        || record.handle.owns_work()
    {
        return Ok(()); // native execution keeps its separate lineage contract
    }
    let mut expected = source.clone();
    expected.proof = Some(state.proof().clone());
    if record.session != expected {
        return Err(unavailable(
            "Saved history did not confirm a read-only attachment",
        ));
    }
    let sources = state.upgrade_chats.entry(source.id).or_default();
    if !sources.iter().any(|previous| previous.source == *source) {
        if sources.len() >= crate::upgrade::handoff::MAX_CHATS {
            return Err(unavailable(
                "Saved history aliases exceed the bounded recovery limit",
            ));
        }
        sources.push(crate::upgrade::handoff::ChatSource {
            source: source.clone(),
            launch: source.launch.clone(),
        });
    }
    Ok(())
}

pub(in crate::host) fn release(
    host: &SharedHost,
    proof: &crate::terminal_ipc::ChatReleaseProof,
    dry_run: bool,
) -> Result<crate::terminal_ipc::ChatReleaseInspection, ProtocolError> {
    let inspection = inspect(host, proof.session.id)?;
    if inspection.proof != *proof {
        return Err(error(
            "The exact native actor or its generation changed; inspect it again",
        ));
    }
    if dry_run {
        checked_release(&host.lock().unwrap_or_else(|p| p.into_inner()), &inspection)?;
    } else {
        let release = PendingRelease::reserve(host, &inspection)?;
        drop(release.close_worker(host)?.finish(host)?);
    }
    Ok(inspection)
}

fn checked_release(
    state: &HostState,
    inspection: &crate::terminal_ipc::ChatReleaseInspection,
) -> Result<(Handle, Session), ProtocolError> {
    if let Some(reason) = &inspection.release_blocked {
        return Err(unavailable(reason.clone()));
    }
    let proof = &inspection.proof;
    validate_proof(proof.session.proof.as_ref(), state.proof())?;
    let (current, handle, source) = inspected_record(state, proof.session.id)?;
    if current.proof != *proof || current.release_blocked.is_some() {
        return Err(error(
            "The exact native actor or its release eligibility changed; inspect it again",
        ));
    }
    Ok((handle, source))
}

pub(super) struct PendingRelease {
    proof: crate::terminal_ipc::ChatReleaseProof,
    source: Session,
    handle: Handle,
    reservation: Reservation,
}

impl PendingRelease {
    /// The caller holds exclusive admission while checking the references and
    /// fencing this exact allocation. Later attaches may retry from durable
    /// history once the fence is released.
    pub(super) fn reserve(
        host: &SharedHost,
        inspection: &crate::terminal_ipc::ChatReleaseInspection,
    ) -> Result<Self, ProtocolError> {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let (handle, source) = checked_release(&state, inspection)?;
        let reservation = Reservation::closing(host, &mut state, &inspection.proof.session)?;
        state.chat_releases.insert(inspection.proof.session.id);
        Ok(Self {
            proof: inspection.proof.clone(),
            source,
            handle,
            reservation,
        })
    }

    /// Repeat full coverage with the allocation fenced. Shared control
    /// admission suffices for a read-only worker and allows unrelated I/O
    /// while transcript loading, comparison and shutdown finish.
    pub(super) fn close_worker(self, host: &SharedHost) -> Result<ClosedRelease, ProtocolError> {
        super::super::account_lifecycle::ensure_idle(host)?;
        self.require_current(host)?;
        let reloaded =
            reload_history(host, &self.proof.session, &self.handle).map_err(unavailable)?;
        if !self
            .handle
            .history_is_covered_by(&reloaded)
            .map_err(unavailable)?
        {
            return Err(unavailable(
                "Reloaded provider history does not cover all resident data",
            ));
        }
        if self.handle.resident_generation() != self.proof.generation {
            return Err(error(
                "The native history generation changed; inspect it again",
            ));
        }
        // A reader only stops paging. A completed writer confirmed teardown
        // before it was reserved. Neither path stops a running provider.
        self.handle.close().map_err(unavailable)?;
        // The worker is now immutable. A page queued before the last detach
        // must also be recoverable before its cache can be dropped.
        if !self
            .handle
            .history_is_covered_by(&reloaded)
            .map_err(unavailable)?
        {
            return Err(unavailable(
                "History changed while its reader closed; resident data was preserved",
            ));
        }
        self.require_current(host)?;
        super::super::agent_execution::flush_observations(
            host,
            self.proof.session.id,
            self.proof.execution_instance,
        )
        .map_err(super::retryable_unavailable)?;
        // Provider history proves the transcript, not the input it never saw.
        super::archive_completed_queue(
            host,
            &self.source,
            self.proof.session.clone(),
            self.proof.execution_instance,
            &self.handle,
        )?;
        Ok(ClosedRelease(self))
    }

    fn require_current(&self, host: &SharedHost) -> Result<(), ProtocolError> {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down || !self.matches(&state) {
            return Err(error(
                "The exact native history reader changed; its successor was preserved",
            ));
        }
        Ok(())
    }

    fn matches(&self, state: &HostState) -> bool {
        let id = self.proof.session.id;
        self.reservation.holds(state, id)
            && state.chats.get(&id).is_some_and(|record| {
                record.handle.same_actor(&self.handle)
                    && record.execution_instance == self.proof.execution_instance
                    && record.subscribers.is_empty()
                    && !record.handle.owns_work()
                    && !history_resolution_pending(state, record)
            })
    }
}

pub(super) struct ClosedRelease(PendingRelease);

impl ClosedRelease {
    /// Hold exclusive admission through capability retirement and resident
    /// removal so cached-origin submissions cannot cross this boundary.
    pub(super) fn finish(self, host: &SharedHost) -> Result<Option<Record>, ProtocolError> {
        let Self(release) = self;
        release.require_current(host)?;
        super::super::agent_execution::registry(host)
            .map_err(unavailable)?
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retire_resident_release(
                &crate::agent_execution::HostedSession::Chat(release.source.clone()),
                release_kind(&release.handle),
            )
            .map_err(unavailable)?;
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let id = release.proof.session.id;
        if !release.matches(&state) {
            return Err(error(
                "The exact native history reader changed; its successor was preserved",
            ));
        }
        state.inventory_changed();
        let retired = state.remove_chat(id);
        if release.handle.is_read_only_history() {
            state.upgrade_chats.remove(&id);
        }
        if let Some(notifications) = state.services.notifications() {
            notifications.retire(id);
        }
        // The caller drops the joined worker and its store outside HostState.
        Ok(retired)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BootId, HostIncarnation, HostSessionId};

    fn host() -> SharedHost {
        Arc::new(HostLock::new(HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("capacity-test"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        })))
    }

    fn session() -> Session {
        Session {
            id: TerminalId::new(),
            launch: chat::Launch {
                provider: Provider::Claude,
                session_id: None,
                recipe: crate::model::LaunchRecipe {
                    program: "/missing-provider-never-constructed".into(),
                    arguments: Vec::new(),
                    working_directory: "/missing-capacity-test-project".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        }
    }

    #[test]
    fn the_resident_census_names_transcripts_held_by_close_and_handoff() {
        use crate::host::client::tests::{terminal_with_transcript, with_resident_census_client};
        use std::path::PathBuf;

        let host = host();
        let mut source = session();
        let original_path = PathBuf::from("/transcripts/original.log");
        let current_path = PathBuf::from("/transcripts/current.log");
        let replacement_path = PathBuf::from("/transcripts/replacement.log");
        let recipe = source.launch.recipe.clone();
        let mut paired = terminal_with_transcript(recipe.clone(), original_path.clone());
        paired.id = source.id;
        source.terminal = Some(Box::new(paired));
        let mut current = source.clone();
        current.terminal.as_mut().unwrap().transcript_path = Some(current_path.clone());
        let close =
            Reservation::removing(&host, &mut host.lock().unwrap(), &source, current).unwrap();

        with_resident_census_client(&host, |client| {
            let resident = client.resident_terminals().unwrap();
            assert_eq!(resident.terminals, [source.id]);
            assert_eq!(resident.transcripts, [current_path, original_path.clone()]);

            drop(close);
            let resident = client.resident_terminals().unwrap();
            assert!(resident.terminals.is_empty());
            assert!(resident.transcripts.is_empty());

            let replacement = terminal_with_transcript(recipe, replacement_path.clone());
            host.lock().unwrap().chat_handoffs.insert(
                source.id,
                TerminalHandoff::new(
                    source.clone(),
                    replacement,
                    0,
                    Default::default(),
                    Instant::now() + ACKNOWLEDGEMENT_GRACE,
                ),
            );
            let resident = client.resident_terminals().unwrap();
            assert_eq!(resident.terminals, [source.id]);
            assert_eq!(resident.transcripts, [original_path, replacement_path]);
        });
    }

    #[test]
    fn shared_chat_removal_allows_exact_cleanup_but_fences_identical_startup() {
        use crate::{
            host::{model::Registry, workspace},
            model::{CardId, CardKind},
            workspace_model::{
                ModelEdit,
                views::{Change, Pane, Scope},
            },
        };
        // A close of a conversation whose provider named it after it
        // started, from a pane that records that name, is the same cleanup;
        // a pane naming another conversation is not.
        for purpose in [
            "startup",
            "transition",
            "close",
            "named close",
            "misnamed close",
        ] {
            let cleanup = matches!(purpose, "close" | "named close");
            let directory = crate::fixture_tempdir().unwrap();
            let host = host();
            host.lock()
                .unwrap()
                .install_model(Registry::at(&directory.path().join("workspace.sqlite")).unwrap());
            workspace::edit(
                &host,
                0,
                ModelEdit::OpenProject {
                    repository: directory.path().into(),
                    name: "Fixture".into(),
                    kind: Default::default(),
                },
            )
            .unwrap();
            let mut source = session();
            source.proof = Some(host.lock().unwrap().proof().clone());
            source.launch.recipe.working_directory = directory.path().into();
            let mut named = source.clone();
            named.launch.session_id = Some("provider-named".into());
            let shown = match purpose {
                "named close" => named.clone(),
                "misnamed close" => {
                    let mut other = source.clone();
                    other.launch.session_id = Some("another-conversation".into());
                    other
                }
                _ => source.clone(),
            };
            let scope = Scope::Worktree {
                repository: directory.path().into(),
                path: directory.path().into(),
            };
            let pane = Pane {
                id: CardId::new(),
                title: "Original chat".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 0.5,
                scope: None,
                kind: CardKind::Chat(shown),
            };
            let model = workspace::edit(
                &host,
                0,
                ModelEdit::SeedView {
                    scope: scope.clone(),
                    panes: vec![pane.clone()],
                    closed: vec![],
                },
            )
            .unwrap();
            let operation = uuid::Uuid::new_v4();
            let removal = ModelEdit::ChangeView {
                scope,
                expected_revision: model.views[0].revision,
                operation,
                change: Change::RemoveSource {
                    registry: model.identity,
                    repository: directory.path().into(),
                    before: pane.clone(),
                    terminal: None,
                    capture: None,
                },
            };
            let reservation = if purpose.ends_with("close") {
                let current = if purpose == "close" {
                    source.clone()
                } else {
                    named.clone()
                };
                Reservation::removing(&host, &mut host.lock().unwrap(), &source, current).unwrap()
            } else if purpose == "transition" {
                Reservation::closing(&host, &mut host.lock().unwrap(), &source).unwrap()
            } else {
                Reservation::new(&host, &source).unwrap().unwrap()
            };
            let result = workspace::edit(&host, 0, removal);
            assert_eq!(result.is_ok(), cleanup, "cleanup={cleanup}: {result:?}");
            let writer = workspace::writer(&host).unwrap();
            assert_eq!(
                writer
                    .lock()
                    .unwrap()
                    .view_operation_seen(operation)
                    .unwrap(),
                cleanup
            );
            let current = workspace::snapshot(&host, None).unwrap();
            assert_eq!(current.views[0].panes.contains(&pane), !cleanup);
            drop(reservation);
            assert!(host.lock().unwrap().chat_close_reservations.is_empty());
        }
    }

    #[test]
    fn same_launch_can_retry_after_pending_admission_and_shutdown_end() {
        let host = host();
        let mut source = session();
        source.launch.session_id = Some("92bec561-2706-4e26-a34d-468f5a67148c".into());
        host.lock().unwrap().shutting_down = true;
        assert!(Reservation::new(&host, &source).err().unwrap().retryable);
        host.lock().unwrap().shutting_down = false;
        let held = Reservation::new(&host, &source).unwrap();
        assert!(Reservation::new(&host, &source).err().unwrap().retryable);
        let mut changed = source.clone();
        changed
            .launch
            .recipe
            .arguments
            .push("--another-source".into());
        assert!(!Reservation::new(&host, &changed).err().unwrap().retryable);
        let mut other_pane = source.clone();
        other_pane.id = TerminalId::new();
        assert!(
            Reservation::new(&host, &other_pane)
                .err()
                .unwrap()
                .retryable
        );
        drop(held);
        assert!(Reservation::new(&host, &source).unwrap().is_some());
    }

    #[test]
    fn rejected_start_precedes_account_setup_and_provider_history_reads() {
        let host = host();
        {
            let mut state = host.lock().unwrap();
            state.native_chat_capacity = 1;
            let occupied = session();
            state.chat_spawning.insert(occupied.id, occupied);
        }
        // This launch cannot pass account/history/adapter setup. Capacity must
        // be the first failure, before any attempt to create its environment.
        let mut rejected = session();
        rejected.launch.session_id = Some("12345678-1234-4234-8234-123456789abc".into());
        let failure = start(&host, 1, rejected, None, false, None, Default::default()).unwrap_err();
        assert_eq!(failure.code, ProtocolErrorCode::ChatCapacity);
        assert!(failure.message.starts_with(
            "No room for another chat: 1 chat is open (1 of them starting), and the limit is 1."
        ));
        assert_eq!(host.lock().unwrap().chat_spawning.len(), 1);
    }

    #[test]
    fn last_slot_is_reserved_atomically_until_its_owner_finishes() {
        let host = host();
        host.lock().unwrap().native_chat_capacity = 1;
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let (ready, results) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let released = Arc::new(std::sync::Mutex::new(released));
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let host = host.clone();
                let barrier = barrier.clone();
                let ready = ready.clone();
                let released = released.clone();
                thread::spawn(move || {
                    barrier.wait();
                    let reservation = Reservation::new(&host, &session());
                    ready.send(reservation.is_ok()).unwrap();
                    if reservation.is_ok() {
                        released.lock().unwrap().recv().unwrap();
                    }
                    drop(reservation);
                })
            })
            .collect();
        barrier.wait();
        let admitted = (0..2)
            .map(|_| results.recv_timeout(Duration::from_secs(2)).unwrap())
            .filter(|admitted| *admitted)
            .count();
        release.send(()).unwrap();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(admitted, 1);
        assert_eq!(usage(&host.lock().unwrap()), 0);
    }

    #[test]
    fn proved_automation_stop_releases_capacity_without_erasing_failure() {
        let host = host();
        let mut state = host.lock().unwrap();
        state.native_chat_capacity = 1;
        let source = session();
        let handle = Handle::fixture_failed_remote();
        let diagnostic = handle
            .failure()
            .expect("failure fixture must retain its diagnostic");
        let instance = uuid::Uuid::new_v4();
        state.chats.insert(
            source.id,
            Record {
                session: source.clone(),
                handle,
                execution_instance: instance,
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                subscribers: BTreeMap::new(),
                observations: BTreeMap::new(),
                completion_observed: true,
                returning_terminal: false,
            },
        );
        assert_eq!(usage(&state), 1);
        assert!(
            state
                .mark_automation_chat_stopped(source.id, uuid::Uuid::new_v4())
                .is_err()
        );
        assert_eq!(usage(&state), 1);

        state
            .mark_automation_chat_stopped(source.id, instance)
            .unwrap();
        assert_eq!(usage(&state), 0);
        assert_eq!(
            state.chats[&source.id].handle.failure().as_deref(),
            Some(diagnostic.as_str())
        );
        assert_eq!(
            status_from_state(&state).residents[0].status,
            "stopped (no slot)"
        );

        state.chats.get_mut(&source.id).unwrap().execution_instance = uuid::Uuid::new_v4();
        state.chat_added(source.id);
        assert_eq!(
            usage(&state),
            1,
            "a replacement requires its own exact stop"
        );
        state.chats.get_mut(&source.id).unwrap().execution_instance = instance;
        assert_eq!(
            usage(&state),
            1,
            "publishing the replacement prunes the old stop"
        );
        state
            .mark_automation_chat_stopped(source.id, instance)
            .unwrap();
        let removed = state.remove_chat(source.id).unwrap();
        state.chats.insert(source.id, removed);
        assert_eq!(usage(&state), 1, "removing the attachment prunes its stop");
    }

    #[test]
    fn failed_start_and_stale_guard_do_not_leak_or_remove_successor_reservations() {
        let host = host();
        let original = session();
        let admission = Reservation::new(&host, &original).unwrap();
        assert!(Reservation::new(&host, &original).is_err());
        let mut successor = original.clone();
        successor.launch.recipe.program = "/successor-provider".into();
        host.lock()
            .unwrap()
            .chat_spawning
            .insert(original.id, successor.clone());
        drop(admission);
        assert_eq!(
            host.lock().unwrap().chat_spawning.get(&original.id),
            Some(&successor)
        );
        host.lock().unwrap().chat_spawning.clear();
        assert!(start(&host, 1, original, None, false, None, Default::default()).is_err());
        assert!(host.lock().unwrap().chat_spawning.is_empty());
    }

    #[test]
    fn pending_same_conversation_is_rejected_before_another_slot_is_consumed() {
        let host = host();
        let mut first = session();
        first.launch.session_id = Some("same-provider-thread".into());
        let reservation = Reservation::new(&host, &first).unwrap();
        let mut second = first.clone();
        second.id = TerminalId::new();
        assert!(Reservation::new(&host, &second).is_err());
        assert_eq!(usage(&host.lock().unwrap()), 1);
        drop(reservation);
        assert_eq!(usage(&host.lock().unwrap()), 0);
    }
    fn closed_history(host: &SharedHost) -> (tempfile::TempDir, Session, Handle) {
        history_reader(host, true)
    }

    fn history_reader(host: &SharedHost, close: bool) -> (tempfile::TempDir, Session, Handle) {
        let directory = crate::fixture_tempdir().unwrap();
        let registry = super::super::super::model::Registry::at(
            &directory.path().join("capacity-model.sqlite"),
        )
        .unwrap();
        host.services()
            .set_execution_registry(Some(Arc::new(std::sync::Mutex::new(registry))));
        let mut source = session();
        source.proof = Some(host.lock().unwrap().proof().clone());
        source.launch.session_id = Some("12345678-1234-4234-8234-123456789abc".into());
        source.launch.recipe.working_directory = directory.path().join("missing-project");
        source.launch.recipe.environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            directory.path().join("claude").to_str().unwrap().into(),
        );
        let project: String = source
            .launch
            .recipe
            .working_directory
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let transcript = directory
            .path()
            .join("claude/projects")
            .join(project)
            .join(format!(
                "{}.jsonl",
                source.launch.session_id.as_ref().unwrap()
            ));
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, serde_json::json!({"type":"user","uuid":"saved-item","parentUuid":null,"sessionId":source.launch.session_id,"message":{"role":"user","content":"durable history body"}}).to_string()+"\n").unwrap();
        let (spec, mut adapter) = chat::protocol::create(&source.launch).unwrap();
        assert!(matches!(
            spec.transport,
            chat::protocol::TransportSpec::History
        ));
        let mut initial = adapter.initialize().unwrap();
        let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
        let handle = Handle::start(
            spec,
            adapter,
            initial,
            store,
            source.launch.session_id.clone(),
            |_| {},
        )
        .unwrap();
        // The reader publishes its read-only reason and its exit as separate
        // events of one frame, and a snapshot can fall between them. Release
        // inspection requires both, so wait for the last.
        crate::test_timing::wait_for("history initialization to complete", || {
            handle
                .snapshot(None)
                .filter(|snapshot| snapshot.read_only_reason.is_some() && snapshot.exited)
        });
        if close {
            handle.close().unwrap();
        }
        host.lock().unwrap().chats.insert(
            source.id,
            Record {
                execution_instance: uuid::Uuid::new_v4(),
                console_recipe: None,
                paired_terminal: None,
                session: source.clone(),
                handle: handle.clone(),
                source_process: None,
                subscribers: BTreeMap::new(),
                observations: BTreeMap::new(),
                completion_observed: true,
                returning_terminal: false,
            },
        );
        (directory, source, handle)
    }

    #[test]
    fn update_reviews_a_live_terminal_under_a_history_readers_id() {
        use crate::model::{LaunchRecipe, TerminalContinuity, TerminalSession};
        use crate::update::impact::{Policy, SessionKind};

        let host = host();
        let (directory, source, reader) = history_reader(&host, false);
        let launch = LaunchRecipe {
            program: "/bin/sleep".into(),
            arguments: vec!["60".into()],
            working_directory: directory.path().into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        crate::host::state::spawn_terminal(
            &host,
            71,
            TerminalSession {
                id: source.id,
                launch: launch.clone(),
                transcript_path: None,
                resume_hint: None,
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe: launch,
                    last_exit: None,
                },
            },
            Default::default(),
        )
        .unwrap();
        let terminal = host.lock().unwrap().terminals[&source.id].handle.clone();
        let review = host
            .lock()
            .unwrap()
            .upgrade_impact(Policy::Interrupt)
            .unwrap();
        assert!(!terminal.is_completed());
        terminal.shutdown().unwrap();
        reader.close().unwrap();
        assert_eq!(review.sessions.len(), 1, "{:?}", review.sessions);
        assert_eq!(review.sessions[0].id, source.id);
        assert_eq!(review.sessions[0].kind, SessionKind::Terminal);
    }

    #[test]
    fn pending_recovery_rejects_close_without_stopping_retained_actor() {
        let host = host();
        let (_directory, source, handle) = history_reader(&host, false);
        host.lock()
            .unwrap()
            .chats
            .get_mut(&source.id)
            .unwrap()
            .subscribers
            .insert(7, false);
        let admission = Reservation::new(&host, &source).unwrap();
        let failure =
            process(&host, 7, ClientRequest::ChatClose { chat_id: source.id }).unwrap_err();
        assert!(failure.message.contains("starting or closing"));
        assert!(
            !handle.is_completed(),
            "recovery's retained reader must not be stopped"
        );
        assert!(
            host.lock().unwrap().chats[&source.id]
                .handle
                .same_actor(&handle)
        );
        assert!(host.lock().unwrap().chat_spawning.contains_key(&source.id));
        let failure = close_terminal_actor(&host, source.id, &handle).unwrap_err();
        assert!(failure.message.contains("starting or closing"));
        assert!(
            !handle.is_completed(),
            "terminal close must preserve the same recovery reader"
        );
        assert!(
            host.lock().unwrap().chats[&source.id]
                .handle
                .same_actor(&handle)
        );
        drop(admission);
        handle.close().unwrap();
    }

    #[test]
    fn close_fences_replacement_before_retirement_and_after_resident_removal() {
        let host = host();
        let (_directory, source, handle) = history_reader(&host, false);
        host.lock()
            .unwrap()
            .chats
            .get_mut(&source.id)
            .unwrap()
            .subscribers
            .insert(0, false);
        let registry = host.services().execution_registry().unwrap();
        // Internal execution client 0 dispatches directly to the shared close
        // handler, avoiding the interactive ownership lookup's earlier lock.
        // Hold the real preflight boundary: close must reserve before waiting
        // on durable retirement, so replacement cannot run provider setup.
        let locked = registry.lock().unwrap();
        let closing_host = host.clone();
        let id = source.id;
        let close = thread::spawn(move || {
            process(&closing_host, 0, ClientRequest::ChatClose { chat_id: id })
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !host.lock().unwrap().chat_spawning.contains_key(&id) {
            assert!(
                Instant::now() < deadline,
                "close did not reserve before retirement preflight"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(Reservation::new(&host, &source).is_err());
        assert!(!handle.is_completed());
        drop(locked);
        assert!(matches!(
            close.join().unwrap().unwrap(),
            ServerResponse::ChatClosed { .. }
        ));
        assert!(!host.lock().unwrap().chats.contains_key(&id));
        assert!(host.lock().unwrap().chat_spawning.is_empty());

        // The same lease must survive the final resident-removal boundary.
        // Otherwise a new same-ID authority could be minted before retired().
        let lease = {
            let mut state = host.lock().unwrap();
            Reservation::closing(&host, &mut state, &source).unwrap()
        };
        let failure = start(
            &host,
            7,
            source.clone(),
            None,
            false,
            None,
            Default::default(),
        )
        .unwrap_err();
        assert!(failure.message.contains("starting or closing"));
        drop(lease);
        assert!(Reservation::new(&host, &source).is_ok());
    }

    #[test]
    fn recovery_reservation_counts_existing_resident_once_above_lowered_limit() {
        let host = host();
        let (directory, source, _) = closed_history(&host);
        let mut admission = Reservation::new(&host, &source).unwrap();
        assert!(admission.is_some());
        {
            let mut state = host.lock().unwrap();
            state.native_chat_capacity = 1;
            Reservation::install(&mut admission, &host, &mut state, &source).unwrap();
            // Even an unclaimed context is custody until its exact owner
            // reconciles it; a cached NoProvider outcome is not a release.
            let context =
                Arc::new(chat::protocol::ExecutionContext::capture(directory.path()).unwrap());
            state.native_actor_startups.insert(
                source.id,
                retained_actor::Startup {
                    local: false,
                    owned_codex: None,
                    source: source.clone(),
                    requested: source.clone(),
                    context,
                    failed_close: None,
                },
            );
            assert_eq!(usage(&state), 1);
            assert_eq!(status_from_state(&state).spawning, 1);
            assert!(require_available(&state).is_err());
        }
        drop(admission);
        assert!(host.lock().unwrap().chats.contains_key(&source.id));
    }
    #[test]
    fn refusal_leads_with_what_happened_and_names_the_next_step() {
        let text = refusal(128, 0, 128);
        let (headline, detail) = text.split_once("\n\n").unwrap();
        assert_eq!(
            headline,
            "No room for another chat: 128 chats are open, and the limit is 128."
        );
        assert!(headline.chars().count() <= 160);
        assert!(detail.starts_with("Close a chat you have finished with, then try again;"));
        assert!(detail.contains("`cagents chat capacity` lists the open ones"));
        assert!(detail.ends_with("run `cagents chat capacity set 160`."));
        // A lowered limit suggests room above what already runs.
        assert!(refusal(130, 2, 1).contains("(2 of them starting), and the limit is 1."));
        assert!(refusal(130, 2, 1).contains("set 162`"));
        let maximum = crate::native_chat_capacity::MAX_LIMIT as usize;
        assert!(!refusal(maximum, 0, maximum).contains("capacity set"));
    }

    #[test]
    fn history_readers_hold_no_slot() {
        let host = host();
        let (_directory, source, _handle) = closed_history(&host);
        let mut state = host.lock().unwrap();
        state.native_chat_capacity = 1;
        assert_eq!(usage(&state), 0);
        assert!(require_available(&state).is_ok());
        let status = status_from_state(&state);
        assert_eq!((status.used, status.resident), (0, 0));
        assert_eq!(status.residents.len(), 1);
        assert_eq!(status.residents[0].chat_id, source.id);
    }

    #[test]
    fn a_writer_replacing_a_history_reader_needs_a_free_slot() {
        let host = host();
        let (_directory, source, _handle) = closed_history(&host);
        {
            let mut state = host.lock().unwrap();
            state.native_chat_capacity = 1;
            let occupied = session();
            state.chat_spawning.insert(occupied.id, occupied);
        }
        let refused = Reservation::new(&host, &source).err().unwrap();
        assert_eq!(refused.code, ProtocolErrorCode::ChatCapacity);
        host.lock().unwrap().chat_spawning.clear();
        let admitted = Reservation::new(&host, &source).unwrap();
        assert!(admitted.is_some());
        assert_eq!(usage(&host.lock().unwrap()), 1);
    }

    #[test]
    fn a_full_daemon_refuses_unreserved_native_adoption_over_a_history_reader() {
        let host = host();
        let (_directory, source, reader) = closed_history(&host);
        let mut retained = source.clone();
        retained.native_continuity = chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        let occupied = session();
        {
            let mut state = host.lock().unwrap();
            state.native_chat_capacity = 1;
            state.chat_spawning.insert(occupied.id, occupied);
        }
        let refusal = super::super::native_recovery::restore_with_admission_for_start(
            &host, 1, &retained, None,
        )
        .unwrap_err();
        assert_eq!(refusal.code, ProtocolErrorCode::ChatCapacity);
        let state = host.lock().unwrap();
        assert!(state.chats[&source.id].handle.same_actor(&reader));
        assert!(!state.chat_spawning.contains_key(&source.id));
        assert_eq!(usage(&state), 1);
    }

    #[test]
    fn a_full_daemon_still_admits_a_history_reader() {
        let host = host();
        {
            let mut state = host.lock().unwrap();
            state.native_chat_capacity = 1;
            let occupied = session();
            state.chat_spawning.insert(occupied.id, occupied);
        }
        let mut saved = session();
        saved.launch.session_id = Some("12345678-1234-4234-8234-123456789abc".into());
        assert_eq!(
            Reservation::new(&host, &saved).err().unwrap().code,
            ProtocolErrorCode::ChatCapacity
        );
        assert!(Reservation::for_history(&host, &saved).unwrap().is_some());
    }

    #[test]
    fn failed_exact_recovery_keeps_the_previous_history_reader() {
        let host = host();
        let (_directory, source, handle) = closed_history(&host);
        // The saved directory now exists, so this exact descriptor attempts a
        // writer rather than a history reader. Its deliberately absent program
        // fails after reservation, without invoking an external provider.
        std::fs::create_dir(&source.launch.recipe.working_directory).unwrap();
        host.lock().unwrap().native_chat_capacity = 1;
        assert!(
            start(
                &host,
                1,
                source.clone(),
                None,
                false,
                None,
                Default::default()
            )
            .is_err()
        );
        let state = host.lock().unwrap();
        assert!(state.chats[&source.id].handle.same_actor(&handle));
        assert!(state.chat_spawning.is_empty());
        assert_eq!(usage(&state), 0);
    }
    #[test]
    fn release_dry_run_and_exact_nonce_preserve_history_and_successor() {
        let host = host();
        let (_directory, source, handle) = closed_history(&host);
        let inspection = inspect(&host, source.id).unwrap();
        assert_eq!(inspection.release_blocked, None);
        release(&host, &inspection.proof, true).unwrap();
        assert!(host.lock().unwrap().chats.contains_key(&source.id));
        let mut stale_generation = inspection.proof.clone();
        stale_generation.generation += 1;
        assert!(release(&host, &stale_generation, false).is_err());
        host.lock()
            .unwrap()
            .chats
            .get_mut(&source.id)
            .unwrap()
            .execution_instance = uuid::Uuid::new_v4();
        assert!(release(&host, &inspection.proof, false).is_err());
        let fresh = inspect(&host, source.id).unwrap();
        release(&host, &fresh.proof, false).unwrap();
        assert!(!host.lock().unwrap().chats.contains_key(&source.id));
        drop(handle);
        let (_, mut adapter) = chat::protocol::create(&fresh.proof.session.launch).unwrap();
        let loaded = adapter.initialize().unwrap();
        assert!(
            loaded.events.iter().any(
                |event| matches!(event, chat::Event::History { items, .. } if !items.is_empty())
            )
        );
    }

    #[test]
    fn release_refuses_attached_transition_and_missing_provider_history() {
        let host = host();
        let (directory, source, _handle) = closed_history(&host);
        host.lock()
            .unwrap()
            .chats
            .get_mut(&source.id)
            .unwrap()
            .subscribers
            .insert(4, false);
        assert!(
            inspect(&host, source.id)
                .unwrap()
                .release_blocked
                .unwrap()
                .contains("attached")
        );
        host.lock()
            .unwrap()
            .chats
            .get_mut(&source.id)
            .unwrap()
            .subscribers
            .clear();
        host.lock()
            .unwrap()
            .chat_spawning
            .insert(source.id, source.clone());
        assert!(
            inspect(&host, source.id)
                .unwrap()
                .release_blocked
                .unwrap()
                .contains("transition")
        );
        host.lock().unwrap().chat_spawning.clear();
        std::fs::remove_dir_all(directory.path().join("claude")).unwrap();
        assert!(
            inspect(&host, source.id)
                .unwrap()
                .release_blocked
                .unwrap()
                .contains("history")
        );
        assert!(host.lock().unwrap().chats.contains_key(&source.id));
    }
    #[test]
    fn exact_recovery_has_one_reservation_and_rejects_the_second_before_setup() {
        let host = host();
        let (_directory, source, _) = closed_history(&host);
        host.lock().unwrap().native_chat_capacity = 1;
        let first = Reservation::new(&host, &source).unwrap();
        assert!(first.is_some());
        assert!(Reservation::new(&host, &source).is_err());
        assert_eq!(usage(&host.lock().unwrap()), 1);
        drop(first);
        assert!(Reservation::new(&host, &source).unwrap().is_some());
    }

    #[test]
    fn live_read_only_paging_worker_can_be_released_without_provider_execution() {
        let host = host();
        let (_directory, source, handle) = history_reader(&host, false);
        assert!(!handle.is_completed());
        assert!(!handle.owns_work());
        let inspection = inspect(&host, source.id).unwrap();
        assert_eq!(inspection.release_blocked, None);
        release(&host, &inspection.proof, false).unwrap();
        assert!(handle.is_completed());
        assert!(!host.lock().unwrap().chats.contains_key(&source.id));
        let (_, mut adapter) = chat::protocol::create(&source.launch).unwrap();
        assert!(!adapter.initialize().unwrap().events.is_empty());
    }

    fn live_history_writer(host: &SharedHost) -> (tempfile::TempDir, Session, Handle) {
        struct Idle;
        impl chat::protocol::Adapter for Idle {
            fn initialize(&mut self) -> Result<chat::protocol::Step, String> {
                Ok(Default::default())
            }
            fn command(&mut self, _: chat::Command) -> Result<chat::protocol::Step, String> {
                Ok(Default::default())
            }
            fn receive(&mut self, _: serde_json::Value) -> Result<chat::protocol::Step, String> {
                Ok(Default::default())
            }
        }
        let (directory, source, _) = closed_history(host);
        let mut recipe = source.launch.recipe.clone();
        recipe.program = "/bin/cat".into();
        recipe.working_directory = std::env::current_dir().unwrap();
        let spec = chat::protocol::ProcessSpec::from(&recipe);
        let (_, mut history) = chat::protocol::create_history(&source.launch).unwrap();
        let item = history
            .initialize()
            .unwrap()
            .events
            .into_iter()
            .find_map(|event| {
                if let chat::Event::History { items, .. } = event {
                    items.into_iter().next()
                } else {
                    None
                }
            })
            .expect("nonempty saved history");
        // Observing an otherwise identical item live stamps local times. These
        // are resident data too and must not be silently discarded on release.
        let mut initial = chat::protocol::Step {
            events: vec![chat::Event::Item(item)],
            ..Default::default()
        };
        let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
        let handle = Handle::start(
            spec,
            Box::new(Idle),
            initial,
            store,
            source.launch.session_id.clone(),
            |_| {},
        )
        .unwrap();
        host.lock()
            .unwrap()
            .chats
            .get_mut(&source.id)
            .unwrap()
            .handle = handle.clone();
        (directory, source, handle)
    }

    #[test]
    fn live_writers_are_protected_and_completed_writers_require_full_coverage() {
        let host = host();
        let (_directory, source, handle) = live_history_writer(&host);
        assert!(Reservation::new(&host, &source).is_err());
        assert!(
            inspect(&host, source.id)
                .unwrap()
                .release_blocked
                .unwrap()
                .contains("owns")
        );
        handle.close().unwrap();
        assert!(!handle.owns_work());
        assert!(
            inspect(&host, source.id)
                .unwrap()
                .release_blocked
                .unwrap()
                .contains("cover")
        );
        assert!(host.lock().unwrap().chats.contains_key(&source.id));
    }

    fn completed_writer(host: &SharedHost) -> (tempfile::TempDir, Session, Handle) {
        use std::os::unix::fs::PermissionsExt;
        let (directory, mut source, _) = closed_history(host);
        std::fs::create_dir(&source.launch.recipe.working_directory).unwrap();
        let program = directory.path().join("completed-provider");
        // A real pipe transport acknowledges initialization and exits normally.
        // Its transcript comes from the real Claude history adapter, not a
        // hand-built Store or a history reader relabeled as a writer.
        std::fs::write(
            &program,
            r#"#!/bin/sh
read -r initialization
id=${initialization#*\"request_id\":\"}
id=${id%%\"*}
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$id"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        source.launch.recipe.program = program.to_string_lossy().into_owned();
        // Enter through the real daemon start path: ordinary UI writers also
        // receive a self-delegation capability, even without a managed Agent.
        let old = host.lock().unwrap().chats.remove(&source.id).unwrap();
        drop(old);
        let ServerResponse::ChatAttached { session, .. } = process_inner(
            host,
            73,
            ClientRequest::ChatStart {
                session: source,
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        )
        .unwrap() else {
            panic!("writer start response")
        };
        let source = session;
        let handle = host.lock().unwrap().chats[&source.id].handle.clone();
        let registry = super::super::super::agent_execution::registry(host).unwrap();
        assert!(
            registry
                .lock()
                .unwrap()
                .retained_agent_authority_source(source.id)
                .unwrap()
                .is_some(),
            "real startup must register self authority; a manually constructed actor misses this contract"
        );
        assert!(
            registry
                .lock()
                .unwrap()
                .agent_for_session(source.id)
                .unwrap()
                .is_none()
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.is_completed() {
            assert!(Instant::now() < deadline, "writer did not finish teardown");
            thread::sleep(Duration::from_millis(5));
        }
        handle.close().unwrap();
        assert!(!handle.is_read_only_history());
        assert!(
            !handle.owns_work(),
            "writer cleanup: {:?}",
            handle.failure()
        );
        let snapshot = handle.snapshot(None).unwrap();
        assert!(snapshot.exited);
        assert!(snapshot.read_only_reason.is_none());
        assert!(snapshot.items.iter().any(|item| matches!(&item.content, chat::ItemContent::Text { text, .. } if text == "durable history body")));
        assert!(
            inspect(host, source.id)
                .unwrap()
                .release_blocked
                .unwrap()
                .contains("attached")
        );
        process_inner(host, 73, ClientRequest::ChatDetach { chat_id: source.id }).unwrap();
        (directory, source, handle)
    }

    #[test]
    fn update_review_blocks_a_pending_return_after_the_provider_stops() {
        use crate::update::impact::{Disposition, Policy, SessionCause};

        let host = host();
        let (_directory, source, handle) = completed_writer(&host);
        assert!(!handle.owns_work());
        let mut state = host.lock().unwrap();
        // The replacement failed after the provider closed. The original
        // record still owns the pending handoff and its retry.
        state.chats.get_mut(&source.id).unwrap().returning_terminal = true;
        let review = state.upgrade_impact(Policy::Interrupt).unwrap();
        assert!(review.blocked());
        assert_eq!(review.sessions.len(), 1, "{:?}", review.sessions);
        let chat = &review.sessions[0];
        assert_eq!(chat.id, source.id);
        assert_eq!(chat.disposition, Disposition::Blocked);
        assert_eq!(chat.reason, SessionCause::ReturningToTerminal);
    }

    #[test]
    fn a_stopped_writer_holds_no_slot_and_resumes_through_admission() {
        let host = host();
        let (_directory, source, _handle) = completed_writer(&host);
        {
            let mut state = host.lock().unwrap();
            state.native_chat_capacity = 1;
            assert!(!holding(&state, &source.id));
            assert_eq!(usage(&state), 0);
            let status = status_from_state(&state);
            assert_eq!((status.used, status.resident), (0, 0));
            assert_eq!(status.residents[0].status, "stopped (no slot)");
            let occupied = session();
            state.chat_spawning.insert(occupied.id, occupied);
        }
        // Nothing here can be stopped to make room, so a full daemon refuses.
        assert_eq!(
            Reservation::new(&host, &source).err().unwrap().code,
            ProtocolErrorCode::ChatCapacity
        );
        host.lock().unwrap().chat_spawning.clear();
        assert!(Reservation::new(&host, &source).unwrap().is_some());
    }

    #[test]
    fn completed_writer_release_checks_saved_bytes_and_stale_generation() {
        for changed in [false, true] {
            let host = host();
            let (_directory, source, handle) = completed_writer(&host);
            let registry = super::super::super::agent_execution::registry(&host).unwrap();
            let token = registry
                .lock()
                .unwrap()
                .retained_agent_authority(source.id)
                .unwrap();
            let inspection = inspect(&host, source.id).unwrap();
            assert!(registry.lock().unwrap().execution_origin(&token).is_ok());
            assert_eq!(inspection.release_blocked, None);
            let mut stale = inspection.proof.clone();
            stale.generation += 1;
            assert!(release(&host, &stale, false).is_err());
            assert!(host.lock().unwrap().chats.contains_key(&source.id));
            if changed {
                std::fs::write(provider_history_path(&source), "").unwrap();
                assert!(release(&host, &inspection.proof, false).is_err());
                assert!(host.lock().unwrap().chats.contains_key(&source.id));
                assert!(handle.snapshot(None).unwrap().items.iter().any(|item| matches!(&item.content, chat::ItemContent::Text { text, .. } if text == "durable history body")));
            } else {
                release(&host, &inspection.proof, false).unwrap();
                assert!(!host.lock().unwrap().chats.contains_key(&source.id));
                assert!(registry.lock().unwrap().execution_origin(&token).is_err());
            }
            if changed {
                assert!(registry.lock().unwrap().execution_origin(&token).is_ok());
            }
        }
    }

    fn provider_history_path(source: &Session) -> std::path::PathBuf {
        let project: String = source
            .launch
            .recipe
            .working_directory
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        std::path::PathBuf::from(&source.launch.recipe.environment["CLAUDE_CONFIG_DIR"])
            .join("projects")
            .join(project)
            .join(format!(
                "{}.jsonl",
                source.launch.session_id.as_ref().unwrap()
            ))
    }

    #[test]
    fn truncated_or_changed_provider_history_cannot_release_the_only_cached_body() {
        for changed in ["", "changed provider body"] {
            let host = host();
            let (_directory, source, handle) = closed_history(&host);
            let proof = inspect(&host, source.id).unwrap().proof;
            let path = provider_history_path(&source);
            let text = std::fs::read_to_string(&path).unwrap();
            std::fs::write(
                &path,
                if changed.is_empty() {
                    String::new()
                } else {
                    text.replace("durable history body", changed)
                },
            )
            .unwrap();
            assert!(
                inspect(&host, source.id)
                    .unwrap()
                    .release_blocked
                    .unwrap()
                    .contains("does not cover")
            );
            assert!(release(&host, &proof, false).is_err());
            assert!(host.lock().unwrap().chats.contains_key(&source.id));
            assert!(handle.snapshot(None).unwrap().items.iter().any(|item| matches!(&item.content, chat::ItemContent::Text { text, .. } if text.contains("durable history body"))));
        }
    }

    #[test]
    fn pending_launches_and_retained_managed_authorities_block_resident_release() {
        use crate::agent_execution::{
            Destination, HostedSession, Origin, Spec, Submit, Surface, Target,
        };
        for pending in [false, true] {
            let host = host();
            let (directory, source, _) = closed_history(&host);
            let mut registry = super::super::super::model::Registry::at(
                &directory.path().join("workspace.sqlite"),
            )
            .unwrap();
            let owned = HostedSession::Chat(source.clone());
            if pending {
                registry
                    .apply(&crate::workspace_model::ModelEdit::OpenProject {
                        repository: directory.path().into(),
                        name: "Fixture".into(),
                        kind: crate::model::ProjectKind::Folder,
                    })
                    .unwrap();
                let accepted = registry
                    .submit_agent(
                        &Origin::User,
                        &Submit {
                            name: None,
                            destination: Destination::New(Spec {
                                provider: Provider::Claude,
                                account: None,
                                target: Target {
                                    repository: directory.path().into(),
                                    directory: directory.path().into(),
                                    placement: None,
                                },
                                surface: Surface::Chat,
                                model: None,
                                permission_mode: None,
                                reasoning_effort: None,
                            }),
                            prompt: "private pending fixture".into(),
                            idempotency_key: "pending-release-test".into(),
                        },
                        1,
                    )
                    .unwrap();
                registry
                    .reserve_agent_launch(accepted.agent.id, &owned)
                    .unwrap();
            } else {
                registry.register_agent_authority(&owned).unwrap();
            }
            assert!(registry.agent_for_session(source.id).unwrap().is_none());
            host.services()
                .set_execution_registry(Some(Arc::new(std::sync::Mutex::new(registry))));
            assert!(
                inspect(&host, source.id)
                    .unwrap()
                    .release_blocked
                    .unwrap()
                    .contains("managed agent")
            );
            assert!(host.lock().unwrap().chats.contains_key(&source.id));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn account_operation_refuses_inspection_before_opening_provider_history() {
        use std::{
            io::Read,
            os::fd::{AsRawFd, FromRawFd},
        };
        let host = host();
        let (directory, source, _) = closed_history(&host);
        let path = provider_history_path(&source);
        let other = directory.path().join("reserved-account");
        std::fs::create_dir(&other).unwrap();
        let homes = crate::account::home::Homes::at(directory.path().join("homes"));
        let store = crate::account::registry::Store::at(directory.path().join("accounts"));
        let reservation = super::super::super::account_lifecycle::Reservation::test_install(
            &host,
            &[crate::account::Account::linked(
                Provider::Claude,
                uuid::Uuid::new_v4(),
                other,
            )],
            store,
            &homes,
        )
        .unwrap();
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(fd >= 0);
        let mut watcher = unsafe { std::fs::File::from_raw_fd(fd) };
        let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        assert!(
            unsafe {
                libc::inotify_add_watch(
                    watcher.as_raw_fd(),
                    cpath.as_ptr(),
                    libc::IN_OPEN | libc::IN_ACCESS,
                )
            } >= 0
        );
        assert!(inspect(&host, source.id).is_err());
        let request = ClientRequest::ChatReleaseInspect { chat_id: source.id };
        assert!(super::super::super::account_lifecycle::admit(&host, &request).is_err());
        let mut events = [0_u8; 256];
        assert_eq!(
            watcher.read(&mut events).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(reservation);
        assert_eq!(inspect(&host, source.id).unwrap().release_blocked, None);
    }

    #[test]
    fn history_release_reservation_prevents_a_new_attached_view() {
        let host = host();
        let (_directory, source, _) = closed_history(&host);
        let inspection = inspect(&host, source.id).unwrap();
        let gate = host.lock().unwrap().control_gate.clone();
        let release = {
            let _exclusive = gate.try_exclusive().unwrap();
            PendingRelease::reserve(&host, &inspection).unwrap()
        };
        let _io = gate.terminal_io();
        assert!(super::super::chat_list_inventory(&host.lock().unwrap()).is_empty());
        assert!(
            process_inner(
                &host,
                9,
                ClientRequest::ChatAttach {
                    session: source.clone()
                }
            )
            .is_err()
        );
        assert!(
            host.lock().unwrap().chats[&source.id]
                .subscribers
                .is_empty()
        );
        drop(release);
        assert!(matches!(
            process_inner(
                &host,
                9,
                ClientRequest::ChatAttach {
                    session: source.clone()
                }
            )
            .unwrap(),
            ServerResponse::ChatAttached { .. }
        ));
        assert!(
            host.lock().unwrap().chats[&source.id]
                .subscribers
                .contains_key(&9)
        );
    }

    #[test]
    fn settling_a_transition_rechecks_an_unsubscribed_reader() {
        let host = host();
        let (_directory, source, _) = closed_history(&host);
        let (signal, pending) = std::sync::mpsc::sync_channel(1);
        {
            let mut state = host.lock().unwrap();
            state.history_retirement = Some(signal);
            state
                .chats
                .get_mut(&source.id)
                .unwrap()
                .subscribers
                .insert(2, false);
        }
        let transition = Reservation::for_history(&host, &source).unwrap().unwrap();
        process_inner(&host, 2, ClientRequest::ChatDetach { chat_id: source.id }).unwrap();
        pending.try_recv().unwrap();
        assert!(inspect(&host, source.id).unwrap().release_blocked.is_some());
        drop(transition);
        pending.try_recv().unwrap();
        let inspection = inspect(&host, source.id).unwrap();
        let release = PendingRelease::reserve(&host, &inspection).unwrap();
        drop(release);
        assert_eq!(
            pending.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        );
    }
    #[test]
    fn unavailable_managed_registry_preserves_reader_until_verified_empty_registry_returns() {
        let host = host();
        let (_directory, source, handle) = history_reader(&host, false);
        let proof = inspect(&host, source.id).unwrap().proof;
        let verified_registry = host.services().take_execution_registry().unwrap();
        let blocked = inspect(&host, source.id).unwrap().release_blocked.unwrap();
        assert!(blocked.contains("registry is unavailable"), "{blocked}");
        assert!(release(&host, &proof, false).is_err());
        assert!(
            !handle.is_completed(),
            "unknown ownership must not even stop paging"
        );
        assert!(
            host.lock().unwrap().chats[&source.id]
                .handle
                .same_actor(&handle)
        );
        assert!(
            verified_registry
                .lock()
                .unwrap()
                .retained_agent_sources(source.id)
                .unwrap()
                .is_empty()
        );
        host.services()
            .set_execution_registry(Some(verified_registry));
        let fresh = inspect(&host, source.id).unwrap();
        assert_eq!(fresh.release_blocked, None);
        release(&host, &fresh.proof, false).unwrap();
        assert!(handle.is_completed());
        assert!(!host.lock().unwrap().chats.contains_key(&source.id));
    }

    fn restore_client(
        host: &SharedHost,
        source: Session,
        client_id: ClientId,
    ) -> (
        Result<chat::client::ClientHandle, chat::StartFailure>,
        std::thread::JoinHandle<()>,
    ) {
        let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        let server_host = host.clone();
        let server = thread::spawn(move || {
            super::super::super::client::serve_fixture_user(server, client_id, server_host);
        });
        (
            chat::client::ClientHandle::fixture_restore(client, source),
            server,
        )
    }

    #[test]
    fn pending_terminal_handoff_can_reattach_and_complete_without_starting_a_writer() {
        use crate::{
            control::ControlClient,
            host::model::Registry,
            model::{CardId, CardKind},
            terminal::RenderStreamFixture,
            workspace_model::{
                ModelEdit,
                views::{Change, Pane, Scope},
            },
        };

        let directory = crate::fixture_tempdir().unwrap();
        let host = host();
        let mut source = session();
        source.launch.recipe.working_directory = directory.path().into();
        source.launch.session_id = Some("12345678-1234-4234-8234-123456789abc".into());
        let proof = host.lock().unwrap().proof().clone();
        source.proof = Some(proof.clone());
        source.launch.recipe.program = "claude".into();
        let recipe = source.launch.terminal_recipe().unwrap();
        // A committed handoff retains the descriptor published by the daemon,
        // including its ownership proof, even after the replacement retires.
        let terminal = crate::model::TerminalSession {
            id: TerminalId::new(),
            launch: recipe,
            continuity: crate::model::TerminalContinuity::Live {
                host_session_id: proof.host_session_id,
                boot_id: proof.boot_id,
                host_incarnation: proof.host_incarnation,
            },
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            resume_hint: None,
            transcript_path: Some("/private/transcript".into()),
        };
        source.terminal = Some(Box::new(crate::model::TerminalSession {
            id: source.id,
            launch: source.launch.recipe.clone(),
            ..terminal.clone()
        }));
        let mut registry = Registry::at(&directory.path().join("workspace.sqlite3")).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: directory.path().into(),
                name: "Fixture".into(),
                kind: Default::default(),
            })
            .unwrap();
        let scope = Scope::Worktree {
            repository: directory.path().into(),
            path: directory.path().into(),
        };
        let pane = Pane {
            id: CardId::new(),
            title: "Original chat".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 1.0,
            scope: None,
            kind: CardKind::Chat(source.clone()),
        };
        registry
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![pane.clone()],
                closed: vec![],
            })
            .unwrap();
        let receipt = TerminalHandoff {
            pane: registry.chat_handoff_pane(source.id).unwrap(),
            ..TerminalHandoff::new(
                source.clone(),
                terminal.clone(),
                1,
                BTreeMap::new(),
                Instant::now() + Duration::from_secs(30),
            )
        };
        assert_eq!(receipt.pane, Some(pane.id));
        let registry = Arc::new(std::sync::Mutex::new(registry));
        {
            let mut state = host.lock().unwrap();
            state
                .services
                .set_execution_registry(Some(registry.clone()));
            state.chat_handoffs.insert(source.id, receipt);
        }
        let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        let server_host = host.clone();
        let server = thread::spawn(move || {
            super::super::super::client::serve_fixture_user(server, 63, server_host);
        });
        let refused =
            match chat::client::ClientHandle::fixture_start_on(client, source.clone(), |_| {}) {
                Err(failure) => failure,
                Ok(_) => panic!("a committed handoff cannot start a second native writer"),
            };
        server.join().unwrap();
        assert_eq!(
            refused.recovery,
            chat::Recovery::Retry,
            "{}",
            refused.message
        );
        let mut changed = source.clone();
        changed
            .launch
            .recipe
            .arguments
            .push("--another-recipe".into());
        assert!(!Reservation::new(&host, &changed).err().unwrap().retryable);
        let (restored, server) = restore_client(&host, source.clone(), 64);
        let restored = restored.unwrap();
        assert_eq!(restored.session(), source);
        assert_eq!(restored.return_terminal().unwrap(), terminal);
        drop(restored);
        server.join().unwrap();
        // The persist worker uses a fresh, unattached connection after restart.
        let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        let server_host = host.clone();
        let server = thread::spawn(move || {
            super::super::super::client::serve_fixture_user(server, 65, server_host);
        });
        let mut client = ControlClient::from_stream(client).unwrap();
        let verify = |client: &mut ControlClient, card, source, terminal| {
            client.request_strict(ClientRequest::VerifyChatTerminalHandoff {
                card,
                source,
                terminal,
            })
        };
        let mut projected = terminal.clone();
        projected.continuity = crate::model::TerminalContinuity::RelaunchAvailable {
            recipe: projected.launch.clone(),
            last_exit: None,
        };
        assert!(matches!(
            verify(&mut client, pane.id, source.id, projected.clone()).unwrap(),
            ServerResponse::Accepted
        ));
        assert!(verify(&mut client, CardId::new(), source.id, projected.clone()).is_err());
        assert!(verify(&mut client, pane.id, TerminalId::new(), projected.clone()).is_err());
        let mut unrelated = projected.clone();
        unrelated.id = TerminalId::new();
        assert!(verify(&mut client, pane.id, source.id, unrelated).is_err());
        let mut wrong_recipe = projected.clone();
        wrong_recipe.launch.arguments.push("--other-recipe".into());
        assert!(verify(&mut client, pane.id, source.id, wrong_recipe).is_err());
        let mut wrong_path = projected.clone();
        wrong_path.transcript_path = Some("/unrelated/transcript".into());
        assert!(verify(&mut client, pane.id, source.id, wrong_path).is_err());

        let stream = RenderStreamFixture::new(|_| {});
        {
            let mut state = host.lock().unwrap();
            assert!(state.chats.is_empty());
            assert!(state.chat_spawning.is_empty());
            assert!(state.native_actor_startups.is_empty());
            assert!(state.terminals.is_empty());
            assert_eq!(state.chat_handoffs[&source.id].source, source);
            let origin = state.chat_handoffs[&source.id].terminal_origin();
            state.reserve_spawn(terminal.id).unwrap();
            state
                .finish_spawn(65, terminal.clone(), stream.handle.clone(), false)
                .unwrap();
            state.terminals.get_mut(&terminal.id).unwrap().chat_handoff = origin;
        }
        let published = Pane {
            kind: CardKind::Terminal(terminal.clone()),
            ..pane.clone()
        };
        let edit = |change| {
            let mut registry = registry.lock().unwrap();
            let expected_revision = registry.view_revision(&scope).unwrap();
            registry
                .apply(&ModelEdit::ChangeView {
                    scope: scope.clone(),
                    expected_revision,
                    operation: uuid::Uuid::new_v4(),
                    change,
                })
                .unwrap();
        };
        edit(Change::Update {
            before: pane.clone(),
            pane: published,
        });
        client.commit_terminal_handoff(terminal.id).unwrap();
        assert!(!host.lock().unwrap().chat_handoffs.contains_key(&source.id));
        assert!(matches!(
            verify(&mut client, pane.id, source.id, projected.clone()).unwrap(),
            ServerResponse::Accepted
        ));
        edit(Change::Remove { id: pane.id });
        assert!(verify(&mut client, pane.id, source.id, projected).is_err());
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn pending_inventory_proves_the_daemon_without_replacing_its_reservation() {
        let host = host();
        let mut source = session();
        source.launch.session_id = Some("12345678-1234-4234-8234-123456789abc".into());
        assert_eq!(source.proof, None);
        let reservation = Reservation::new(&host, &source).unwrap().unwrap();
        let ServerResponse::ChatListed { sessions } =
            process_inner(&host, 61, ClientRequest::ChatList).unwrap()
        else {
            panic!("pending inventory response")
        };
        let mut expected = source.clone();
        expected.proof = Some(host.lock().unwrap().proof().clone());
        assert_eq!(sessions, vec![expected]);
        assert_eq!(
            host.lock().unwrap().chat_spawning.get(&source.id),
            Some(&source)
        );
        drop(reservation);
        assert!(host.lock().unwrap().chat_spawning.is_empty());
        assert!(host.lock().unwrap().chats.is_empty());
    }

    #[test]
    fn proofless_client_restore_of_a_pending_start_reports_transition_not_identity_mismatch() {
        let host = host();
        let mut source = session();
        source.launch.session_id = Some("12345678-1234-4234-8234-123456789abc".into());
        assert_eq!(source.proof, None);
        let reservation = Reservation::new(&host, &source).unwrap().unwrap();
        // This is the real client handshake, inventory lookup and attach over
        // the actual daemon request dispatcher, not a direct ChatStart call.
        let (result, server) = restore_client(&host, source.clone(), 62);
        let failure = match result {
            Err(failure) => failure,
            Ok(_) => panic!("a pending provider start must not be replaced"),
        };
        server.join().unwrap();
        assert_eq!(failure.recovery, chat::Recovery::Retry);
        assert_eq!(failure.message, "Chat is already starting or closing");
        assert_eq!(
            host.lock().unwrap().chat_spawning.get(&source.id),
            Some(&source)
        );
        assert!(host.lock().unwrap().chats.is_empty());
        drop(reservation);
        assert!(host.lock().unwrap().chat_spawning.is_empty());
    }

    fn wait_for_client_history(client: &chat::client::ClientHandle, read_only: bool) {
        client.set_visible(true).unwrap();
        crate::test_timing::wait_for("the real client to receive saved history", || {
            let snapshot = client.snapshot();
            // A reader's single initial frame applies its history, read-only
            // reason and exit one event at a time, so a view can attach between
            // them. Release requires the settled reader, so wait for its exit.
            ((!read_only || (snapshot.read_only_reason.is_some() && snapshot.exited))
                && snapshot.items.iter().any(|item| matches!(&item.content, chat::ItemContent::Text { text, .. } if text.contains("durable history body"))))
            .then_some(())
        });
    }

    #[test]
    fn explicit_history_opens_read_only_when_its_checkout_returns() {
        use std::os::unix::{fs::PermissionsExt, net::UnixStream};

        let host = host();
        let (fixture, mut source, _) = history_reader(&host, true);
        host.lock().unwrap().chats.remove(&source.id);
        source.id = TerminalId::new();
        source.proof = None;
        let marker = fixture.path().join("provider-started");
        let program = fixture.path().join("provider");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\nprintf started > '{}'\nexit 91\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        source.launch.recipe.program = program.to_str().unwrap().into();

        assert!(!source.launch.recipe.working_directory.exists());
        let (client, server) = UnixStream::pair().unwrap();
        let selected = source.clone();
        let requester = thread::spawn(move || {
            chat::client::ClientHandle::fixture_connect(
                client,
                selected,
                chat::Intent::OpenHistory,
                None,
            )
        });
        std::fs::create_dir(&source.launch.recipe.working_directory).unwrap();
        let server_host = host.clone();
        let server = thread::spawn(move || {
            super::super::super::client::serve_fixture_user(server, 71, server_host);
        });
        let first = requester.join().unwrap().unwrap();
        wait_for_client_history(&first, true);
        let execution = host.lock().unwrap().chats[&source.id].execution_instance;

        let (client, retry_server) = UnixStream::pair().unwrap();
        let server_host = host.clone();
        let retry_server = thread::spawn(move || {
            super::super::super::client::serve_fixture_user(retry_server, 72, server_host);
        });
        let retry = chat::client::ClientHandle::fixture_connect(
            client,
            source.clone(),
            chat::Intent::OpenHistory,
            None,
        )
        .unwrap();
        assert_eq!(first.session(), retry.session());
        assert_eq!(
            host.lock().unwrap().chats[&source.id].execution_instance,
            execution
        );
        assert!(!marker.exists());
        drop(retry);
        drop(first);
        retry_server.join().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn explicit_history_reattaches_the_exact_saved_reader_after_daemon_restart() {
        use std::os::unix::net::UnixStream;

        let previous = host();
        let (fixture, source, _) = history_reader(&previous, false);
        let registry = previous.services().execution_registry();
        let connect = |host: &SharedHost, client_id, session: Session| {
            let (client, server) = UnixStream::pair().unwrap();
            let host = host.clone();
            let server = thread::spawn(move || {
                super::super::super::client::serve_fixture_user(server, client_id, host);
            });
            let result = chat::client::ClientHandle::fixture_connect(
                client,
                session,
                chat::Intent::OpenHistory,
                None,
            );
            (result, server)
        };
        let (first, server) = connect(&previous, 71, source.clone());
        let first = first.unwrap();
        wait_for_client_history(&first, true);
        let saved = first.session();
        assert_eq!(saved, source);
        drop(first);
        server.join().unwrap();
        drop(previous);

        std::fs::create_dir(&saved.launch.recipe.working_directory).unwrap();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("restarted-capacity-test"),
            boot_id: BootId::new("new-boot"),
            host_incarnation: HostIncarnation::new("new-incarnation"),
        };
        let state = HostState::new(proof.clone());
        state.services.set_execution_registry(registry);
        let current = Arc::new(HostLock::new(state));
        let (restored, restored_server) = connect(&current, 72, saved.clone());
        let restored = restored.unwrap();
        wait_for_client_history(&restored, true);
        let mut expected = saved.clone();
        expected.proof = Some(proof);
        assert_eq!(restored.session(), expected);
        let execution = current.lock().unwrap().chats[&saved.id].execution_instance;

        let mut other_account = saved.clone();
        other_account.launch.recipe.environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            fixture
                .path()
                .join("another-account")
                .to_str()
                .unwrap()
                .into(),
        );
        let (wrong, wrong_server) = connect(&current, 73, other_account);
        assert!(
            wrong.is_err(),
            "the old proof must not bypass exact matching"
        );
        wrong_server.join().unwrap();

        let (retry, retry_server) = connect(&current, 74, saved.clone());
        let retry = retry.unwrap();
        assert_eq!(retry.session(), expected);
        let state = current.lock().unwrap();
        assert_eq!(state.chats[&saved.id].execution_instance, execution);
        assert!(!state.chats[&saved.id].handle.owns_work());
        drop(state);
        drop(retry);
        drop(restored);
        retry_server.join().unwrap();
        restored_server.join().unwrap();
    }

    #[test]
    fn explicit_history_with_a_distinct_id_reads_while_the_writer_stays_live() {
        use std::os::unix::net::UnixStream;

        let host = host();
        let (_directory, source, writer) = live_history_writer(&host);
        assert!(writer.owns_work());
        assert!(!source.launch.recipe.working_directory.exists());

        let mut reader = source.clone();
        reader.id = TerminalId::new();
        reader.proof = None;
        assert!(
            Reservation::new(&host, &reader).is_err(),
            "a second writer is still refused"
        );
        let (client, server) = UnixStream::pair().unwrap();
        let server_host = host.clone();
        let server = thread::spawn(move || {
            super::super::super::client::serve_fixture_user(server, 74, server_host);
        });
        let id = reader.id;
        let reader = chat::client::ClientHandle::fixture_connect(
            client,
            reader,
            chat::Intent::OpenHistory,
            None,
        )
        .unwrap();
        wait_for_client_history(&reader, true);
        {
            let state = host.lock().unwrap();
            assert!(state.chats[&source.id].handle.owns_work());
            assert!(!state.chats[&id].handle.owns_work());
            assert_eq!(usage(&state), 1);
        }
        drop(reader);
        server.join().unwrap();
        writer.close().unwrap();
    }

    #[test]
    fn explicit_history_does_not_send_a_start_to_a_legacy_daemon() {
        use crate::terminal_ipc::{
            ClientEnvelope, PROTOCOL_VERSION, ServerEnvelope, ServerMessage, read_frame,
            write_frame,
        };
        use std::{io::Read, os::unix::net::UnixStream, time::Duration};

        let host = host();
        let (_fixture, mut source, _) = history_reader(&host, true);
        source.proof = None;
        let proof = host.lock().unwrap().proof().clone();
        let (client, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let legacy = thread::spawn(move || {
            let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            assert!(matches!(hello.request, ClientRequest::Connect { .. }));
            write_frame(
                &mut peer,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(hello.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof,
                            resumed: Vec::new(),
                        },
                    },
                },
            )
            .unwrap();
            let mut byte = [0];
            assert_eq!(peer.read(&mut byte).unwrap(), 0);
        });

        let failure = chat::client::ClientHandle::fixture_connect(
            client,
            source,
            chat::Intent::OpenHistory,
            None,
        )
        .err()
        .unwrap();
        assert!(
            failure
                .message
                .contains("open this saved conversation read-only")
        );
        legacy.join().unwrap();
    }

    #[test]
    fn released_history_reopens_through_real_client_restore_even_when_directory_returns() {
        use std::os::unix::fs::PermissionsExt;
        for (writer, directory_returns) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let host = host();
            let (directory, mut source, _) = if writer {
                let result = completed_writer(&host);
                std::fs::remove_dir(&result.1.launch.recipe.working_directory).unwrap();
                result
            } else {
                history_reader(&host, false)
            };
            let marker = directory.path().join("provider-started");
            let program = if writer {
                std::path::PathBuf::from(&source.launch.recipe.program)
            } else {
                directory.path().join("provider")
            };
            std::fs::write(
                &program,
                format!(
                    "#!/bin/sh\nprintf started > '{}'\nexit 91\n",
                    marker.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
            source.launch.recipe.program = program.to_string_lossy().into_owned();
            host.lock()
                .unwrap()
                .chats
                .get_mut(&source.id)
                .unwrap()
                .session = source.clone();
            let (first, server) = restore_client(&host, source.clone(), 41);
            let first = first.unwrap();
            wait_for_client_history(&first, !writer);
            assert_eq!(first.session(), source);
            assert!(first.snapshot().items.iter().any(|item| matches!(&item.content, chat::ItemContent::Text { text, .. } if text.contains("durable history body"))));
            drop(first);
            server.join().unwrap();
            assert!(
                host.lock().unwrap().chats[&source.id]
                    .subscribers
                    .is_empty()
            );

            let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
            let server_host = host.clone();
            let server =
                thread::spawn(move || super::super::super::client::serve(server, 42, server_host));
            let mut control = crate::control::ControlClient::from_stream(client).unwrap();
            control.authenticate(Default::default()).unwrap();
            let ServerResponse::ChatReleaseInspected { inspection } = control
                .fixture_request(ClientRequest::ChatReleaseInspect { chat_id: source.id })
                .unwrap()
            else {
                panic!("release inspection response")
            };
            assert_eq!(inspection.release_blocked, None);
            assert!(matches!(
                control
                    .fixture_request(ClientRequest::ChatRelease {
                        proof: inspection.proof,
                        dry_run: false
                    })
                    .unwrap(),
                ServerResponse::ChatReleased { dry_run: false, .. }
            ));
            drop(control);
            server.join().unwrap();
            assert!(!host.lock().unwrap().chats.contains_key(&source.id));
            if directory_returns {
                std::fs::create_dir(&source.launch.recipe.working_directory).unwrap();
            }

            let pending = session();
            {
                let mut state = host.lock().unwrap();
                state.native_chat_capacity = 1;
                state.chat_spawning.insert(pending.id, pending.clone());
            }
            // A full daemon still shows saved history: the reader runs no
            // provider and holds no slot.
            let (restored, server) = restore_client(&host, source.clone(), 44);
            let restored = restored.unwrap();
            wait_for_client_history(&restored, true);
            assert_eq!(usage(&host.lock().unwrap()), 1);
            host.lock().unwrap().chat_spawning.remove(&pending.id);
            assert_eq!(restored.session(), source);
            assert!(restored.snapshot().read_only_reason.is_some());
            assert!(restored.snapshot().items.iter().any(|item| matches!(&item.content, chat::ItemContent::Text { text, .. } if text.contains("durable history body"))));
            assert!(
                !marker.exists(),
                "restoring history must never execute the provider program"
            );
            assert!(
                host.lock().unwrap().chats[&source.id]
                    .handle
                    .is_read_only_history()
            );
            assert!(!host.lock().unwrap().chats[&source.id].handle.owns_work());
            // Explicit continuation uses the exact currently authenticated
            // reader descriptor, not a fabricated retirement or new source.
            let ServerResponse::ChatResumePrepared { session: prepared } = process_inner(
                &host,
                0,
                ClientRequest::ChatPrepareResume {
                    source: source.clone(),
                },
            )
            .unwrap() else {
                panic!("exact history preparation expected")
            };
            assert_eq!(prepared, source);
            let mut changed = source.clone();
            changed.launch.recipe.working_directory = directory.path().join("another-project");
            assert!(
                process_inner(
                    &host,
                    0,
                    ClientRequest::ChatPrepareResume { source: changed }
                )
                .is_err()
            );
            host.lock()
                .unwrap()
                .chat_spawning
                .insert(source.id, source.clone());
            assert!(
                process_inner(
                    &host,
                    0,
                    ClientRequest::ChatPrepareResume {
                        source: source.clone()
                    }
                )
                .is_err()
            );
            host.lock().unwrap().chat_spawning.remove(&source.id);
            assert!(
                !marker.exists(),
                "preparation must never execute the provider"
            );
            drop(restored);
            server.join().unwrap();
            // Join the owned reader before dropping its host; a final callback
            // must not become the last host owner and drop its own worker.
            let reader = host
                .lock()
                .unwrap()
                .chats
                .remove(&source.id)
                .unwrap()
                .handle;
            reader.close().unwrap();
        }
    }

    #[test]
    fn saved_history_preparation_retries_pending_transitions_without_changing_identity() {
        for pending in 0..4 {
            let host = host();
            let (directory, source, handle) = history_reader(&host, false);
            let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
            let server_host = host.clone();
            let server = thread::spawn(move || {
                super::super::super::client::serve(server, 81, server_host);
            });
            let mut control = crate::control::ControlClient::from_stream(client).unwrap();
            control.authenticate(Default::default()).unwrap();
            {
                let mut state = host.lock().unwrap();
                match pending {
                    0 => state.shutting_down = true,
                    1 => {
                        state.chat_spawning.insert(source.id, source.clone());
                    }
                    2 => {
                        state.native_actor_startups.insert(
                            source.id,
                            retained_actor::Startup {
                                local: false,
                                owned_codex: None,
                                source: source.clone(),
                                requested: source.clone(),
                                failed_close: None,
                                context: Arc::new(
                                    chat::protocol::ExecutionContext::capture(directory.path())
                                        .unwrap(),
                                ),
                            },
                        );
                    }
                    3 => state.chats.get_mut(&source.id).unwrap().returning_terminal = true,
                    _ => unreachable!(),
                }
            }
            let refused = control
                .fixture_request(ClientRequest::ChatPrepareResume {
                    source: source.clone(),
                })
                .unwrap_err();
            let mut changed = source.clone();
            changed
                .launch
                .recipe
                .arguments
                .push("--different-recipe".into());
            {
                let mut state = host.lock().unwrap();
                state.shutting_down = false;
                state.chat_spawning.remove(&source.id);
                state.native_actor_startups.remove(&source.id);
                state.chats.get_mut(&source.id).unwrap().returning_terminal = false;
            }
            // The global shutdown gate may refuse before examining identity.
            // Once admission reopens, a different recipe remains permanent.
            let conflict = control
                .fixture_request(ClientRequest::ChatPrepareResume { source: changed })
                .unwrap_err();
            let prepared = control
                .fixture_request(ClientRequest::ChatPrepareResume {
                    source: source.clone(),
                })
                .unwrap();
            let same_actor = host.lock().unwrap().chats[&source.id]
                .handle
                .same_actor(&handle);
            drop(control);
            server.join().unwrap();
            handle.close().unwrap();
            assert!(
                matches!(
                    refused,
                    crate::control::ControlError::Remote {
                        retryable: true,
                        ..
                    }
                ),
                "pending case {pending}: {refused}"
            );
            assert!(
                matches!(
                    conflict,
                    crate::control::ControlError::Remote {
                        retryable: false,
                        ..
                    }
                ),
                "descriptor conflict in case {pending}: {conflict}"
            );
            assert!(
                matches!(prepared, ServerResponse::ChatResumePrepared { session } if session == source)
            );
            assert!(
                same_actor,
                "preparation must keep the original paging actor"
            );
        }
    }

    #[test]
    fn missing_saved_history_retries_unknown_ownership_but_blocks_managed_and_native_sources() {
        let host = host();
        let (_directory, source, _) = closed_history(&host);
        let proof = inspect(&host, source.id).unwrap().proof;
        release(&host, &proof, false).unwrap();
        let registry = host.services().take_execution_registry().unwrap();
        let (missing, server) = restore_client(&host, source.clone(), 51);
        let missing = match missing {
            Err(failure) => failure,
            Ok(_) => panic!("an unreadable owner registry must not admit history"),
        };
        server.join().unwrap();
        assert!(host.lock().unwrap().chats.is_empty());
        assert!(host.lock().unwrap().chat_spawning.is_empty());
        host.services()
            .set_execution_registry(Some(registry.clone()));
        let (repaired, server) = restore_client(&host, source.clone(), 52);
        let repaired = repaired.unwrap();
        wait_for_client_history(&repaired, true);
        let same_source = repaired.session() == source;
        drop(repaired);
        server.join().unwrap();
        let proof = inspect(&host, source.id).unwrap().proof;
        release(&host, &proof, false).unwrap();
        registry
            .lock()
            .unwrap()
            .register_agent_authority(&crate::agent_execution::HostedSession::Chat(source.clone()))
            .unwrap();
        let (managed, server) = restore_client(&host, source.clone(), 53);
        let managed = match managed {
            Err(failure) => failure,
            Ok(_) => panic!("managed history requires its owned-agent route"),
        };
        server.join().unwrap();
        registry
            .lock()
            .unwrap()
            .retire_agent_authority(&crate::agent_execution::HostedSession::Chat(source.clone()))
            .unwrap();
        let mut durable = source.clone();
        durable.native_continuity = chat::NativeContinuity::Durable {
            provider_version: "test".into(),
        };
        let native =
            process_inner(&host, 51, ClientRequest::ChatAttach { session: durable }).unwrap_err();
        let mut wrong_daemon = source;
        wrong_daemon.proof = None;
        let proof = process_inner(
            &host,
            51,
            ClientRequest::ChatAttach {
                session: wrong_daemon,
            },
        )
        .unwrap_err();
        assert!(host.lock().unwrap().chats.is_empty());
        assert!(host.lock().unwrap().chat_spawning.is_empty());
        assert_eq!(
            missing.recovery,
            chat::Recovery::Retry,
            "{}",
            missing.message
        );
        assert!(same_source);
        assert_eq!(
            managed.recovery,
            chat::Recovery::Blocked,
            "{}",
            managed.message
        );
        assert!(!native.retryable);
        assert!(!proof.retryable);
    }

    #[test]
    fn old_epoch_history_recovery_uses_real_handshake_without_launching_65_providers() {
        use std::os::unix::fs::PermissionsExt;
        let started = Instant::now();
        let host = host();
        let (directory, template, _) = closed_history(&host);
        let original = inspect(&host, template.id).unwrap();
        release(&host, &original.proof, false).unwrap();
        let program = directory.path().join("must-not-run-provider");
        let marker = directory.path().join("provider-was-started");
        std::fs::write(
            &program,
            format!("#!/bin/sh\ntouch '{}'\nexit 91\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        for index in 0..65 {
            // Half the run exercises a restored cwd. Neither filesystem state
            // may select the provider constructor instead of forced History.
            if index == 32 {
                std::fs::create_dir(&template.launch.recipe.working_directory).unwrap();
            }
            let mut source = template.clone();
            source.id = TerminalId::new();
            source.launch.recipe.program = program.to_string_lossy().into_owned();
            source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
            source.proof.as_mut().unwrap().host_incarnation =
                HostIncarnation::new("previous-daemon");
            let transcript = provider_history_path(&source);
            std::fs::write(&transcript, serde_json::json!({"type":"user","uuid":format!("item-{index}"),"parentUuid":null,"sessionId":source.launch.session_id,"message":{"role":"user","content":"durable history body"}}).to_string()+"\n").unwrap();
            let (client, server) = restore_client(&host, source.clone(), 100 + index);
            let client = client.unwrap();
            wait_for_client_history(&client, true);
            let mut expected = source.clone();
            expected.proof = Some(host.lock().unwrap().proof().clone());
            assert_eq!(client.session(), expected);
            let witness = client
                .authenticated_upgrade_recovery()
                .expect("actual Resolve/Attach witness");
            assert!(witness.validate());
            assert_eq!(witness.source(), &source);
            assert_eq!(witness.replacement(), &expected);
            {
                let state = host.lock().unwrap();
                let reader = &state.chats[&source.id];
                assert!(reader.handle.is_read_only_history());
                assert!(!reader.handle.owns_work());
                assert!(!reader.subscribers.contains_key(&0));
                assert!(!reader.observations.contains_key(&0));
            }
            assert!(!marker.exists(), "automatic restore launched a provider");
            if index == 0 {
                let mut older_alias = source.clone();
                older_alias.proof.as_mut().unwrap().host_incarnation =
                    HostIncarnation::new("still-older-window");
                let (second, second_server) = restore_client(&host, older_alias.clone(), 301);
                let second = second.unwrap();
                wait_for_client_history(&second, true);
                assert_eq!(second.session(), expected);
                let second_witness = second.authenticated_upgrade_recovery().unwrap();
                assert!(second_witness.validate());
                assert_eq!(second_witness.source(), &older_alias);
                let mut changed_account = older_alias.clone();
                changed_account
                    .launch
                    .recipe
                    .environment
                    .insert("CLAUDE_CONFIG_DIR".into(), "/different-account".into());
                assert!(register_saved_history_alias(&host, &changed_account).is_err());
                drop(second);
                second_server.join().unwrap();
            }
            drop(client);
            server.join().unwrap();
            let release_proof = inspect(&host, source.id).unwrap();
            assert_eq!(release_proof.release_blocked, None);
            release(&host, &release_proof.proof, false).unwrap();
        }
        assert!(host.lock().unwrap().chats.is_empty());
        assert!(!marker.exists());
        eprintln!(
            "65 exact history handshakes and releases: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn history_preview_preserves_an_attached_view_and_unrelated_live_consent() {
        struct Idle;
        impl chat::protocol::Adapter for Idle {
            fn initialize(&mut self) -> Result<chat::protocol::Step, String> {
                Ok(Default::default())
            }
            fn command(&mut self, _: chat::Command) -> Result<chat::protocol::Step, String> {
                Ok(Default::default())
            }
            fn receive(&mut self, _: serde_json::Value) -> Result<chat::protocol::Step, String> {
                Ok(Default::default())
            }
        }
        let host = host();
        let (directory, source, _) = history_reader(&host, false);
        let (view, server) = restore_client(&host, source.clone(), 71);
        let view = view.unwrap();
        wait_for_client_history(&view, true);
        // A genuine fixture-owned pipe process supplies unrelated live work.
        let mut live = session();
        live.proof = Some(host.lock().unwrap().proof().clone());
        live.launch.recipe.program = "/bin/cat".into();
        live.launch.recipe.working_directory = directory.path().to_path_buf();
        let spec = chat::protocol::ProcessSpec::from(&live.launch.recipe);
        let mut initial = chat::protocol::Step::default();
        let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
        let handle = Handle::start(spec, Box::new(Idle), initial, store, None, |_| {}).unwrap();
        host.lock().unwrap().chats.insert(
            live.id,
            Record {
                execution_instance: uuid::Uuid::new_v4(),
                console_recipe: None,
                paired_terminal: None,
                session: live.clone(),
                handle: handle.clone(),
                source_process: None,
                subscribers: BTreeMap::new(),
                observations: BTreeMap::new(),
                completion_observed: false,
                returning_terminal: false,
            },
        );
        let preview = |client_id| {
            let (stream, socket) = std::os::unix::net::UnixStream::pair().unwrap();
            let server_host = host.clone();
            let worker = thread::spawn(move || {
                super::super::super::client::serve(socket, client_id, server_host)
            });
            let proof = host.lock().unwrap().proof().clone();
            crate::host::upgrade_inspect::InspectionClient::fixture_inspect_history(
                stream, &source, proof,
            )
            .unwrap();
            worker.join().unwrap();
        };
        preview(72);
        let generation = host.lock().unwrap().inventory_generation;
        let before = host
            .lock()
            .unwrap()
            .upgrade_impact(crate::update::impact::Policy::WhenIdle)
            .unwrap();
        assert!(before.sessions.iter().any(|session| session.id == live.id));
        preview(73);
        let after = host
            .lock()
            .unwrap()
            .upgrade_impact(crate::update::impact::Policy::WhenIdle)
            .unwrap();
        assert_eq!(host.lock().unwrap().inventory_generation, generation);
        assert!(before.preserves_consent(&after));
        assert!(!handle.is_completed());
        assert!(view.is_connected());
        assert_eq!(view.session(), source);
        assert!(
            host.lock().unwrap().chats[&source.id]
                .subscribers
                .contains_key(&71)
        );
        assert!(
            inspect(&host, source.id)
                .unwrap()
                .release_blocked
                .unwrap()
                .contains("attached")
        );
        drop(view);
        server.join().unwrap();
        handle.close().unwrap();
        host.lock().unwrap().chats.remove(&live.id);
        let inspection = inspect(&host, source.id).unwrap();
        release(&host, &inspection.proof, false).unwrap();
    }

    #[test]
    fn outdated_background_tasks_check_allows_none_but_protects_nonzero() {
        assert!(background_tasks_clear(true, None));
        assert!(background_tasks_clear(true, Some(0)));
        assert!(!background_tasks_clear(true, Some(1)));
        assert!(!background_tasks_clear(false, None));
        assert!(background_tasks_clear(false, Some(0)));
        assert!(!background_tasks_clear(false, Some(1)));
    }

    #[test]
    fn outdated_record_detection_handles_old_versions_and_unstamped_test_builds() {
        use crate::daemon::holder_registry::{BuildIdentity, Kind, Process, Record};
        let process = Process::read(std::process::id() as i32).unwrap();
        let mut record = Record {
            version: 4,
            build: Some(BuildIdentity::current(Kind::Native)),
            kind: Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: crate::daemon::read_boot_id().unwrap(),
            terminal: TerminalId::new(),
            holder: process.clone(),
            root: process,
        };
        assert!(!is_outdated_record(&record));
        record.build.as_mut().unwrap().version =
            format!("{}+local.abc1234", crate::build_version::PRODUCT);
        assert!(
            !is_outdated_record(&record),
            "same product version with local stamp matches unstamped test harness"
        );
        record.build.as_mut().unwrap().version = "0.2.9".into();
        assert!(is_outdated_record(&record));
        record.build = None;
        assert!(is_outdated_record(&record));
    }

    #[test]
    fn history_preview_waits_for_a_cold_reader_to_announce_its_saved_frame() {
        use crate::host::upgrade_inspect::InspectionClient;
        let host = host();
        let (_directory, source, _) = history_reader(&host, false);
        // Release the resident reader, so inspection starts a cold one.
        let inspection = inspect(&host, source.id).unwrap();
        release(&host, &inspection.proof, false).unwrap();
        assert!(host.lock().unwrap().chats.is_empty());
        // Attach returns once the reader runs, before it applies its saved
        // frame. Hold it there past the 64 reads, 5 ms apart, that inspection
        // once allowed before leaving the pane out of cold history (#3058).
        let release_reader =
            chat::runtime::hold_history_reader(&source.launch.recipe.working_directory);
        let (stream, socket) = std::os::unix::net::UnixStream::pair().unwrap();
        let server_host = host.clone();
        let server =
            thread::spawn(move || super::super::super::client::serve(socket, 81, server_host));
        let proof = host.lock().unwrap().proof().clone();
        let previewed = source.clone();
        let started = Instant::now();
        let preview = thread::spawn(move || {
            InspectionClient::fixture_inspect_history(stream, &previewed, proof)
        });
        const POLLING_BUDGET: Duration = Duration::from_millis(64 * 5);
        crate::test_timing::wait_for(
            "inspection to wait past the polling budget for the held reader",
            || {
                (preview.is_finished()
                    || (InspectionClient::fixture_awaited_change(source.id)
                        && started.elapsed() > POLLING_BUDGET))
                    .then_some(())
            },
        );
        let reader = host.lock().unwrap().chats[&source.id].handle.clone();
        let held = reader.snapshot(None).unwrap();
        assert!(
            !held.exited && held.read_only_reason.is_none(),
            "the held reader applied its saved frame before release"
        );
        drop(release_reader);
        preview.join().unwrap().unwrap();
        server.join().unwrap();
        let settled = reader.snapshot(None).unwrap();
        assert!(settled.exited && settled.read_only_reason.is_some());
        assert!(reader.is_read_only_history() && !reader.owns_work());
    }
}
