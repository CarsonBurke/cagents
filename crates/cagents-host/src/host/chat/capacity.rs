//! Resident actors, in-flight starts and retained startup custody share one budget.
use super::*;

pub(in crate::host) mod provider_retirement;
mod reservations;
pub(in crate::host) use reservations::{Holder, Reservations};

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
    !record.handle().is_read_only_history()
        && (!record.handle().is_completed()
            || (record.handle().owns_work() && !state.automation_chat_stopped(record)))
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

/// Starts, closes and releases under way. A conversation changing accounts is
/// one of them, first as its original and then as the session taking it over.
/// A reader being opened is not: it takes no place from a start beside it.
fn reserved(state: &HostState) -> impl Iterator<Item = &TerminalId> {
    state
        .chat_spawning
        .owners()
        .map(|session| &session.id)
        .filter(|id| {
            !state.account_moves.get(id).is_some_and(|successor| {
                holding(state, successor)
                    || state.chat_spawning.owner(successor).is_some()
                    || state.native_actor_startups.contains_key(successor)
            })
        })
}

/// Held agents whose helper still runs their provider with no resident here.
/// Each keeps its place, so reconnecting its console never waits for someone
/// to close another chat. One being reconnected or closed is counted by its
/// reservation, and one whose helper died has no provider left to count.
fn held(state: &HostState) -> impl Iterator<Item = (TerminalId, &super::super::state::HeldAgent)> {
    state.held_agents().filter(move |(id, held)| {
        state.awaiting_console(*id).is_some()
            && state.chat_spawning.owner(id).is_none()
            && !state.native_actor_startups.contains_key(id)
            && held.helper.is_current()
    })
}

/// Distinct slots in use: residents that can hold provider work, plus each
/// start, close, startup custody or held agent not already counted through
/// its resident.
/// A start that replaces a history reader counts, since it will run.
/// Opening or releasing a history reader never does ([`Holder::Reader`]).
pub(in crate::host) fn usage(state: &HostState) -> usize {
    occupied(state) + held(state).count()
}

/// The slots in use without those held agents keep.
fn occupied(state: &HostState) -> usize {
    holders(state)
        + reserved(state).filter(|id| !holding(state, id)).count()
        + state
            .native_actor_startups
            .keys()
            .filter(|id| !holding(state, id) && state.chat_spawning.owner(id).is_none())
            .count()
}

fn pending(state: &HostState) -> usize {
    reserved(state).count()
        + state
            .native_actor_startups
            .keys()
            .filter(|id| state.chat_spawning.owner(id).is_none())
            .count()
}

/// How many slots the refusal suggests adding when it names the setting.
const SUGGESTED_INCREASE: usize = 32;

/// Whether another start of `session`'s conversation is under way. A reader
/// of it writes nothing, so neither waits for the other. The session taking a
/// conversation over on another account starts while its original, already
/// closed, stays reserved.
pub(super) fn starting_elsewhere(state: &HostState, session: &Session) -> bool {
    state.chat_spawning.owners().any(|pending| {
        pending.id != session.id
            && state.account_moves.get(&pending.id) != Some(&session.id)
            && same_conversation(&pending.launch, &session.launch)
    })
}

pub(super) fn require_available(state: &HostState) -> Result<(), ProtocolError> {
    require_below_limit(state, usage(state))
}

/// Whether a retained conversation other than a held agent's may be adopted.
/// Its provider already runs, so the places held agents keep don't stand in
/// the way of recovering it.
pub(super) fn require_adoptable(state: &HostState) -> Result<(), ProtocolError> {
    require_below_limit(state, occupied(state))
}

fn require_below_limit(state: &HostState, used: usize) -> Result<(), ProtocolError> {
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
        .stream()
        .subscribers
        .keys()
        .any(|&client| client != super::super::agent_execution::EXECUTION_CLIENT)
}

/// Whether `record` is hosted by an outdated retained actor helper whose
/// build differs from the running daemon.
pub(super) fn is_outdated_actor(record: &Record) -> bool {
    record.handle().native_continuity().is_retained_actor()
        && record
            .handle()
            .actor_identity()
            .is_some_and(|identity| is_outdated_identity(record.session().id, &identity))
}

/// Whether `record` is hosted by a macOS retained chat helper from a version
/// without the Darwin readiness-socket handshake (#11296, 0.2.19 and older),
/// which should be replaced once no turn is at work instead of waiting for
/// prompt-cache expiry. Always `false` on non-macOS hosts.
#[cfg(target_os = "macos")]
pub(super) fn needs_immediate_helper_replacement(record: &Record) -> bool {
    record.handle().native_continuity().is_retained_actor()
        && record
            .handle()
            .actor_identity()
            .is_some_and(|identity| identity.record.predates_macos_watch_fix())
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
/// way, which no window shows, and which no transition holds. One from another
/// version is no sooner chosen: after an update every helper is.
struct Spare {
    id: TerminalId,
    handle: Handle,
    /// Hosted by a helper from another version, which exits with its provider.
    outdated: bool,
    /// A window keeps it in a background tab.
    open: bool,
    finished_at: u64,
    /// Its agent, whose starts [`stop_spare`] excludes while it stops.
    agent: Option<crate::model::AgentId>,
}

fn spare(state: &HostState, id: TerminalId, record: &Record) -> Option<Spare> {
    let handle = &record.handle();
    let outdated = is_outdated_actor(record);
    if !handle.native_continuity().is_retained_actor()
        || handle.actor_identity().is_none()
        || !can_stop(state, id, record)
        || record.any_visible()
        || (outdated && (handle.confirmed_session_id().is_none() || handle.failure().is_some()))
    {
        return None;
    }
    let finished_at = handle.finished_at()?;
    Some(Spare {
        id,
        handle: handle.clone(),
        outdated,
        open: record.has_subscribers(),
        finished_at,
        agent: None,
    })
}

fn can_stop(state: &HostState, id: TerminalId, record: &Record) -> bool {
    let handle = &record.handle();
    at_rest(state, id, record)
        && background_tasks_clear(is_outdated_actor(record), handle.background_tasks())
        // A job or wakeup the provider scheduled runs only while it does.
        && handle
            .schedule_pending_until()
            .is_none_or(|until| until <= crate::chat::now_ms().unwrap_or_default())
}

/// Whether nothing is under way in chat `id` or on its way there, and no
/// transition holds it. A command that its last turn left running or what its
/// provider scheduled can still go on.
fn at_rest(state: &HostState, id: TerminalId, record: &Record) -> bool {
    let handle = &record.handle();
    let outdated = is_outdated_actor(record);
    let no_live_terminal = if outdated {
        record
            .session()
            .terminal
            .as_ref()
            .is_none_or(|terminal| !state.terminals.contains_key(&terminal.id))
    } else {
        record.session().terminal.is_none()
    };
    let settled = !handle.is_close_only()
        && holds_slot(state, record)
        && !handle.is_completed()
        && handle.takes_courier()
        && handle.update_activity() == (false, true)
        && handle.background_subagents().is_empty();
    let untouched = !record.returning_terminal()
        && record.paired_terminal.is_none()
        && no_live_terminal
        && !state.chat_spawning.contains_key(&id)
        && !state.native_actor_startups.contains_key(&id)
        && !state.native_closing.contains_key(&id)
        && !state.chat_handoffs.contains_key(&id)
        && !state.chat_close_reservations.contains_key(&id);
    settled && untouched && !input_waits(state, id, record)
}

/// Whether something is still to be given to the running provider: follow-ups
/// a window holds until it can send them, a compaction, or a command the
/// daemon has begun.
fn input_waits(state: &HostState, id: TerminalId, record: &Record) -> bool {
    state.held_followups.is_held(id)
        || state
            .services
            .mailbox()
            .is_some_and(|courier| courier.has_pending_compaction(id))
        || is_handed_work(state, id, record)
}

/// Whether a message is on its way to the provider of chat `id`, which says
/// that it is at work only once it has it.
pub(in crate::host) fn is_handed_work(state: &HostState, id: TerminalId, record: &Record) -> bool {
    state
        .chat_work_instances
        .get(&id)
        .is_some_and(|(instance, work)| {
            *instance == record.execution_instance() && work.has_pending()
        })
}

/// `id`'s agent, if any, when stopping it holds up nothing the daemon owes
/// it; `Err` when it is an automation's, its agent has a run or launch
/// unfinished or could not start again before a newer version is back, a
/// message waits for it, or the registry can't say.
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
            .is_some()
        || registry.agent_waits_for_newer(agent.id).map_err(owed)?;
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
        if state.shutting_down() || usage(&state) < state.native_chat_capacity {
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
    spares.sort_by_key(|spare| (spare.open, spare.finished_at));
    spares.into_iter().any(|spare| stop_spare(host, spare))
}

/// Asks an idle actor to stop at the generation the daemon last heard, and once
/// more if only that was out of date: text and items reach the daemon without
/// an announcement, and a refusal is what tells it of them. The actor still
/// decides whether it is idle. After another turn the caller's reasons for
/// choosing this chat no longer hold, so it is not asked again.
fn ask_while_idle<E>(
    handle: &Handle,
    generation: u64,
    ask: impl Fn(u64) -> Result<bool, E>,
) -> Result<bool, E> {
    let finished_at = handle.finished_at();
    if ask(generation)? {
        return Ok(true);
    }
    let current = handle.resident_generation();
    if current == generation || handle.finished_at() != finished_at {
        return Ok(false);
    }
    ask(current)
}

/// Stops an idle provider, as [`ask_while_idle`] asks. With `park` its chat
/// counts as paused, so whatever is sent to it next reopens it; otherwise, or
/// when its helper can't, the chat has ended.
fn stop_while_idle(
    id: TerminalId,
    handle: &Handle,
    generation: u64,
    park: bool,
    detached: crate::daemon::owned_children::DetachedWork,
) -> Result<bool, chat::runtime::RetirementUnconfirmed> {
    let park = park && handle.supports_provider_retirement();
    #[cfg(test)]
    let park = park && !outdated_test_override::forces_legacy_stop(id);
    #[cfg(not(test))]
    let _ = id;
    ask_while_idle(handle, generation, |generation| {
        if park {
            handle.try_retire_idle_provider(generation, detached)
        } else {
            // Older retained helpers (such as 0.2.9) predate
            // `try_retire_idle_provider` but support `try_stop_if_idle`,
            // which enforces all helper-side `IdleClose::Capacity` safety
            // checks (background tasks, scheduled work, queued messages,
            // pending inputs). Never fall back to `try_close_if_idle`,
            // which skips them.
            Ok(handle.try_stop_if_idle(generation, detached)?)
        }
    })
}

/// Stops one candidate under a teardown fence, after checking again that it
/// is the same attachment, still qualifies and still owes nothing. Its
/// agent's start gate keeps a prompt from being sent to it meanwhile; one
/// already starting is left alone rather than waited for, since its start
/// may itself be making room. The actor refuses unless it is idle, as
/// [`ask_while_idle`] says. A chat that an agent or a saved pane can reopen is
/// parked, as the idle timer would; any other would only keep what is sent to
/// it waiting.
fn stop_spare(host: &SharedHost, candidate: Spare) -> bool {
    let gate = candidate
        .agent
        .map(|agent| super::super::agent_execution::start_gate(host, agent));
    let _starts = match gate
        .as_deref()
        .map(super::super::agent_execution::begin_start)
    {
        Some(None) => return false,
        starts => starts.flatten(),
    };
    let generation = candidate.handle.resident_generation();
    let (fence, registry, current) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = state.chats.get(&candidate.id) else {
            return false;
        };
        if !record.handle().same_attachment(&candidate.handle)
            || spare(&state, candidate.id, record).is_none()
        {
            return false;
        }
        let source = record.session();
        let current = record.current_session();
        let registry = state.services.execution_registry();
        let Ok(fence) = Reservation::closing(host, &mut state, &source) else {
            return false;
        };
        // A send that races the stop waits for it, then reopens the chat.
        state
            .retiring_providers
            .insert(candidate.id, Arc::default());
        (fence, registry, current)
    };
    let mut reopens = false;
    if let Some(registry) = registry {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let Ok(waiting) = registry.pending_message_lineages() else {
            return false;
        };
        if owes_nothing(&registry, candidate.id, &waiting) != Ok(candidate.agent) {
            return false;
        }
        let saved = || {
            let lineage = registry
                .session_lineage(candidate.id)?
                .unwrap_or(crate::agent_execution::Lineage(candidate.id));
            Ok::<_, String>(
                registry.lineage_agent(lineage)?.is_none()
                    && registry.chat_pane_descriptor(candidate.id)?.as_ref() == Some(&current),
            )
        };
        reopens = candidate.handle.confirmed_session_id().is_some()
            && candidate.handle.failure().is_none()
            && (candidate.agent.is_some() || saved().unwrap_or(false));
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
    let stopped = stop_while_idle(
        candidate.id,
        &candidate.handle,
        generation,
        reopens,
        detached,
    );
    match stopped {
        Ok(true) => {
            drop(stopping);
            if candidate.handle.provider_confirmed_stopped() {
                super::super::agent_execution::note_interrupted_provider_ended(
                    host,
                    fence.source(),
                );
            }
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
        Err(unconfirmed) => {
            // Its helper may still act on the request, so this chat stays
            // reserved until it can't. The one that needs room doesn't wait.
            unconfirmed.wait_aside(move |error| {
                tracing::debug!(chat = %candidate.id, %error, "could not stop an idle chat to make room");
                stopping.defer_until_settled();
                drop(fence);
            });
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
    pub(super) fn source(&self) -> &Session {
        &self.source
    }

    /// Fence teardown through durable retirement, including the interval after
    /// its resident record is removed and before its old authority is retired.
    pub(super) fn closing(
        host: &SharedHost,
        state: &mut HostState,
        source: &Session,
    ) -> Result<Self, ProtocolError> {
        Self::fence(host, state, source, Holder::Owner)
    }

    /// Fence only the ID of a read-only history reader being installed or
    /// released, leaving its conversation free to start under another.
    pub(super) fn reading(
        host: &SharedHost,
        state: &mut HostState,
        source: &Session,
    ) -> Result<Self, ProtocolError> {
        Self::fence(host, state, source, Holder::Reader)
    }

    fn fence(
        host: &SharedHost,
        state: &mut HostState,
        source: &Session,
        holder: Holder,
    ) -> Result<Self, ProtocolError> {
        if state.chat_spawning.contains_key(&source.id) {
            return Err(error("Chat is already starting or closing"));
        }
        state.chat_spawning.hold(source.id, source.clone(), holder);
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
        Self::new_with_source(host, source, None, None, None, false)
    }

    /// A full daemon first makes room by stopping a finished chat nobody is
    /// looking at (see [`make_room`]), then admits again under every fence.
    /// `reconnecting` is a start that names an earlier daemon's process, and
    /// so may replace a saved transcript this daemon opened of it.
    pub(super) fn new_with_source(
        host: &SharedHost,
        source: &Session,
        terminal_proof: Option<&HostSessionProof>,
        retrying: Option<&retained_actor::Startup>,
        replacing: Option<&CloseTarget>,
        reconnecting: bool,
    ) -> Result<Option<Self>, ProtocolError> {
        let admit = || {
            Self::admit(
                host,
                source,
                terminal_proof,
                Holder::Owner,
                retrying,
                replacing,
                reconnecting,
            )
        };
        match admit() {
            Err(refused) if refused.code == ProtocolErrorCode::ChatCapacity && make_room(host) => {
                admit()
            }
            admitted => admitted,
        }
    }

    /// Admits a read-only history reader, which never holds a slot. A
    /// distinct reader can show saved history while that conversation's
    /// writer starts, or still owns its work.
    pub(super) fn for_history(
        host: &SharedHost,
        source: &Session,
    ) -> Result<Option<Self>, ProtocolError> {
        Self::admit(host, source, None, Holder::Reader, None, None, false)
    }

    fn admit(
        host: &SharedHost,
        source: &Session,
        terminal_proof: Option<&HostSessionProof>,
        holder: Holder,
        retrying: Option<&retained_actor::Startup>,
        replacing: Option<&CloseTarget>,
        reconnecting: bool,
    ) -> Result<Option<Self>, ProtocolError> {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down() {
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
        let writes = holder == Holder::Owner;
        // A failed startup may still be writing its conversation, which stops
        // another writer; a reader only may not take its ID.
        let unsettled = if writes {
            retained_actor::local_startup_conflicts(&state, source, retrying)
        } else {
            state
                .native_actor_startups
                .get(&source.id)
                .is_some_and(|pending| pending.local_source().is_some())
        };
        if unsettled {
            return Err(retryable_unavailable(
                "The provider's startup cleanup is still unconfirmed",
            ));
        }
        state.settle_returning_chats();
        if let Some(record) = state.chats.get(&source.id) {
            // An exact live Codex terminal pair is an attachment, not admission.
            // Authenticate it before allowing the existing fast path to run.
            let paired = (terminal_proof.is_some() || source.owns_codex_listener())
                && record.handle().owns_work()
                && source.launch.provider == Provider::Codex
                && record.session().launch.provider == Provider::Codex
                && record.handle().session_id() == source.launch.session_id
                && record.session().terminal.as_ref().is_some_and(|terminal| {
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
                && record.session().launch.provider == Provider::Codex
                && record.session().terminal.as_ref().is_some_and(|terminal| {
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
            if record.returning_terminal()
                || (record.handle().owns_work()
                    && !replacing.is_some_and(|owner| owner.replaces_completed(record)))
            {
                if record.session().launch.provider != source.launch.provider
                    || record.session().launch.recipe != source.launch.recipe
                    || record.handle().session_id() != source.launch.session_id
                {
                    return Err(error("Existing chat has a different exact launch"));
                }
                return Err(retryable_unavailable(
                    "Chat already owns work or a pending handoff; attach to its existing view",
                ));
            }
            if !(reconnecting && record.handle().is_read_only_history()) {
                validate_proof(source.proof.as_ref(), state.proof())?;
            }
            if record.session().launch.provider != source.launch.provider
                || record.session().launch.recipe != source.launch.recipe
                || record.handle().session_id() != source.launch.session_id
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
        if writes
            && state.chats.values().any(|record| {
                let mut launch = record.session().launch.clone();
                launch.session_id = record.handle().session_id();
                record.handle().owns_work()
                    && same_conversation(&launch, &source.launch)
                    && !replacing.is_some_and(|owner| owner.replaces_completed(record))
            })
        {
            return Err(retryable_unavailable(
                "This exact conversation already owns work; attach to its existing chat",
            ));
        }
        if writes && starting_elsewhere(&state, source) {
            return Err(retryable_unavailable(
                "This exact conversation is already starting",
            ));
        }
        if writes {
            super::super::recovery_admission::admit_chat(&state, source)?;
        }
        // A resident that already holds a slot keeps it for its own
        // recovery, and a session taking a conversation over on another
        // account has its original's. Replacing a history reader with a
        // writer needs one.
        let takes_over = state.account_moves.values().any(|id| *id == source.id);
        if writes && retrying.is_none() && !takes_over && !holding(&state, &source.id) {
            require_available(&state)?;
        }
        state.chat_spawning.hold(source.id, source.clone(), holder);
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
    let held: Vec<_> = held(state).collect();
    let listed = state.chats.len() + held.len();
    crate::terminal_ipc::ChatCapacity {
        // A held agent's row stands for a running provider like the others.
        resident: (holders(state) + held.len()) as u32,
        spawning: pending(state) as u32,
        limit: state.native_chat_capacity as u32,
        used: (occupied(state) + held.len()) as u32,
        residents: state
            .chats
            .iter()
            .map(|(&id, record)| crate::terminal_ipc::ChatCapacityResident {
                chat_id: id,
                provider: record.session().launch.provider,
                status: if state.chat_spawning.owner(&id).is_some() {
                    "starting".into()
                } else if record.handle().is_read_only_history() {
                    "saved history only (no slot)".into()
                } else if !holds_slot(state, record) {
                    "stopped (no slot)".into()
                } else if record.handle().is_completed() {
                    "closed".into()
                } else {
                    format!("{:?}", record.handle().activity())
                },
                release_blocked: if record.handle().owns_work()
                    && !state.automation_chat_stopped(record)
                {
                    Some("Actor owns live or unconfirmed provider work".into())
                } else if record.has_subscribers() {
                    Some("A client is attached".into())
                } else if !record.handle().is_read_only_history() && !record.handle().is_completed()
                {
                    Some("Writer teardown is unconfirmed".into())
                } else if state.chat_spawning.contains_key(&id)
                    || state.native_closing.contains_key(&id)
                    || state.chat_handoffs.contains_key(&id)
                    || record.returning_terminal()
                {
                    Some("Ownership transition is pending".into())
                } else if record.paired_terminal.is_some() || record.session().terminal.is_some() {
                    Some("Paired terminal ownership remains".into())
                } else {
                    None
                },
            })
            .chain(held.iter().filter_map(|(id, held)| {
                Some(crate::terminal_ipc::ChatCapacityResident {
                    chat_id: *id,
                    provider: held.sources.last()?.launch.provider,
                    status: "console disconnected".into(),
                    release_blocked: Some(
                        "The agent is still running; press Try again in its pane".into(),
                    ),
                })
            }))
            .take(4096)
            .collect(),
        omitted_residents: listed.saturating_sub(4096) as u32,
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
    if record.handle().actor_identity().is_some() {
        let session = record.current_session();
        return Ok((crate::terminal_ipc::ChatReleaseInspection {
            proof: crate::terminal_ipc::ChatReleaseProof {
                session,
                generation: record.handle().resident_generation(),
                execution_instance: record.execution_instance(),
            },
            release_blocked: Some("The actor retains native provider ownership; use its authenticated close operation".into()),
        }, record.handle(), record.session()));
    }
    let ServerResponse::ChatAttached { session, snapshot } = installed_session_snapshot(
        &state.services.sandbox_approvals(),
        &record.session(),
        &record.handle(),
    )
    .map_err(unavailable)?
    else {
        unreachable!()
    };
    let blocked = if state.shutting_down() {
        Some("Daemon is shutting down")
    } else if state.chat_spawning.contains_key(&id)
        || state.native_closing.contains_key(&id)
        || state.native_actor_startups.contains_key(&id)
        || state.chat_handoffs.contains_key(&id)
        || record.returning_terminal()
    {
        Some("A native ownership transition is pending")
    } else if record.handle().owns_work() {
        Some(
            "The actor is live or still owns unconfirmed backend work; idle does not authorize release",
        )
    } else if record.has_subscribers() {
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
        || !record.handle().background_subagents().is_empty()
    {
        Some("The actor still reports pending or delegated work")
    } else if !snapshot.subagents.is_empty() {
        Some("Child transcript preservation is not yet verified; its resident history is preserved")
    } else if !record.handle().is_read_only_history() && !record.handle().is_completed() {
        Some("The writer has not finished provider teardown")
    } else if !snapshot.exited
        || (record.handle().is_read_only_history() && snapshot.read_only_reason.is_none())
    {
        Some("The history reader or completed writer has not settled")
    } else if session.launch.session_id.is_none() && !record.handle().is_read_only_history() {
        Some("The provider conversation identity is unconfirmed")
    } else {
        None
    };
    Ok((
        crate::terminal_ipc::ChatReleaseInspection {
            proof: crate::terminal_ipc::ChatReleaseProof {
                session,
                generation: snapshot.generation,
                execution_instance: record.execution_instance(),
            },
            release_blocked: blocked.map(str::to_owned),
        },
        record.handle(),
        record.session(),
    ))
}

pub(super) fn history_resolution_pending(state: &HostState, record: &Record) -> bool {
    let now = Instant::now();
    record.handle().is_read_only_history()
        && state.chat_resolutions.values().any(|attempt| {
            attempt.pins_history(record.session().id, record.execution_instance(), now)
        })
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

/// Opens a saved conversation to read. A long Claude one opens from its end,
/// and is read whole once an earlier page is asked for.
fn load_saved_page(session: &Session) -> Result<LoadedHistory, chat::protocol::SetupError> {
    require_history_owner_stopped(session)?;
    if session.launch.provider == Provider::Claude {
        let length = chat::protocol::claude_transcript_length(&session.launch);
        for bytes in chat::protocol::claude_history_endings(length) {
            match chat::protocol::create_claude_history_page(&session.launch, bytes)
                .and_then(load_history_adapter)
            {
                Ok(page) => return Ok(page),
                Err(error) => tracing::debug!(bytes, %error, "Reading more of a transcript"),
            }
        }
    }
    chat::protocol::create_history_for_start(&session.launch)
        .and_then(load_history_adapter)
        .map_err(
            |error| match chat::protocol::saved_transcript(&session.launch) {
                Ok(chat::protocol::SavedTranscript::Missing) => {
                    chat::protocol::SetupError::Unavailable(chat::failure::HISTORY_NOT_SAVED.into())
                }
                _ => error,
            },
        )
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
    if !session.launch.opens_saved_history()
        || session.terminal.is_some()
        || session.owned_codex_listener.is_some()
        || session.native_continuity.retains_provider()
    {
        return Err(error(
            "Read-only history must name a conversation that its provider saved",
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
        if state.shutting_down()
            || state.chat_spawning.contains_key(&session.id)
            || state.native_closing.contains_key(&session.id)
            || state.chat_handoffs.contains_key(&session.id)
        {
            return Err(retryable_unavailable("The saved history is changing"));
        }
        if let Some(record) = state.chats.get_mut(&session.id) {
            if record.session() != session
                || !record.handle().is_read_only_history()
                || record.handle().session_id() != session.launch.session_id
                || record.handle().owns_work()
                || record.returning_terminal()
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
    install_saved_history(host, client, session, None)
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
    let Some(source) = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .stopped_automation_history(source)
        .map_err(retryable_unavailable)?
    else {
        return Ok(None);
    };
    let mut session = source.clone();
    session.proof = Some(host.proof().clone());
    session.native_continuity = chat::NativeContinuity::ReconnectOnly;
    install_saved_history(host, client, session, Some((registry, &source))).map(Some)
}

/// The settings the conversation of `session` goes on with, as far as what is
/// saved of it tells, since its agent isn't there to ask. A window shows them
/// under the message box until the next message brings that back.
fn saved_settings(host: &SharedHost, session: &Session) -> Vec<chat::Event> {
    let settings = super::super::agent_execution::continuation::goes_on_with(host, session);
    let mode = settings
        .mode
        .map(|mode| chat::Event::PermissionMode(Some(mode)));
    let model = settings.model.map(|model| chat::Event::Models {
        models: Vec::new(),
        selected: Some(model.id),
        reasoning: model.reasoning,
        acp_reasoning_observed: None,
    });
    mode.into_iter().chain(model).collect()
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
        load_saved_page(&session)
    }
    .map_err(setup_error)?;
    if automation.is_none() {
        // Before the end, so that whoever sees that has them too.
        let events = &mut initial.events;
        let end = events
            .iter()
            .position(|event| matches!(event, chat::Event::Exited { .. }))
            .unwrap_or(events.len());
        events.splice(end..end, saved_settings(host, &session));
    }
    spec.messages = crate::host::agent_execution::mailbox::recognizer(host, session.id);
    let store = chat::runtime::preflight_for_start(&spec, &mut initial).map_err(setup_error)?;
    let environment = spec.environment.clone();
    let weak = Arc::downgrade(host);
    let id = session.id;
    let (ready, initialized) = automation
        .is_some()
        .then(|| std::sync::mpsc::sync_channel(1))
        .unzip();
    let execution_instance = uuid::Uuid::new_v4();
    let handle = Handle::start_owned(
        &host.services().chat_workers(),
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
            changed_owned(&weak, id, execution_instance, update);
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
                if registry
                    .stopped_automation_history(source)
                    .map_err(retryable_unavailable)?
                    .is_none()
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
        if state.shutting_down()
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
            let subscribers = if client == 0 {
                BTreeMap::new()
            } else {
                BTreeMap::from([(client, false)])
            };
            let observations = if client == 0 {
                BTreeMap::new()
            } else {
                BTreeMap::from([(client, observation)])
            };
            let stream = super::presentation::ChatStream::shared(
                handle.clone(),
                execution_instance,
                &session,
                subscribers,
                observations,
            );
            let record = Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                stream,
                completion_observed: false,
            };
            let response = session_snapshot(&record.session(), &record.handle())
                .map_err(retryable_unavailable)?;
            if saved.is_some()
                && !matches!(&response, ServerResponse::ChatAttached { snapshot, .. }
                    if snapshot.exited && snapshot.read_only_reason.is_some())
            {
                return Err(retryable_unavailable(
                    "The automation history reader did not confirm its saved transcript",
                ));
            }
            record
                .handle()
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
    session.proof = Some(host.proof().clone());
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
    if !source.is_saved_claude_history() || !record.handle().is_read_only_history() {
        return Ok(None);
    }
    validate_proof(source.proof.as_ref(), state.proof())?;
    if record.session() != *source
        || record.handle().session_id() != source.launch.session_id
        || record.handle().owns_work()
    {
        return Err(unavailable(
            "The exact saved-history reader changed; no provider was started",
        ));
    }
    if record.returning_terminal()
        || state.shutting_down()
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
        || !record.handle().is_read_only_history()
        || record.handle().owns_work()
    {
        return Ok(()); // native execution keeps its separate lineage contract
    }
    let mut expected = source.clone();
    expected.proof = Some(state.proof().clone());
    if record.session() != expected {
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
        // Rereading a long transcript to release its reader takes a while, and
        // is no reason to refuse a start of the conversation meanwhile.
        let reservation = if handle.is_read_only_history() {
            Reservation::reading(host, &mut state, &inspection.proof.session)?
        } else {
            Reservation::closing(host, &mut state, &inspection.proof.session)?
        };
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
        if state.shutting_down() || !self.matches(&state) {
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
                record.handle().same_actor(&self.handle)
                    && record.execution_instance() == self.proof.execution_instance
                    && !record.has_subscribers()
                    && !record.handle().owns_work()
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
mod tests;
