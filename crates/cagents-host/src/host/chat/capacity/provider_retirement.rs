//! Stop idle providers whose next managed prompt can reopen the same conversation.
use super::*;
use crate::host::{account_lifecycle, agent_execution, service, state::DeliberateClose};
use crate::upgrade::handoff::CloseReason;
use std::{
    collections::BTreeMap,
    sync::{Condvar, Mutex},
};

const CHECK_INTERVAL: Duration = Duration::from_secs(60);
#[cfg(target_os = "macos")]
const IMMEDIATE_REPLACEMENT_INTERVAL: Duration = Duration::from_secs(1);
const RETRY_BACKOFF: Duration = Duration::from_secs(5 * 60);
const UNKNOWN_CACHE_IDLE: Duration = Duration::from_secs(30 * 60);
/// How long after its latest request an idle Codex stops. Its cache doesn't
/// matter here: OpenAI keeps it, and a resumed thread sends the same
/// instructions, history and cache key, so it still reads it.
const CODEX_IDLE: Duration = Duration::from_secs(5 * 60);

#[cfg(target_os = "macos")]
static WAKE: std::sync::LazyLock<(Mutex<u64>, Condvar)> =
    std::sync::LazyLock::new(|| (Mutex::new(0), Condvar::new()));

#[cfg(target_os = "macos")]
pub(in crate::host) fn wake() {
    let (lock, changed) = &*WAKE;
    let mut generation = lock.lock().unwrap_or_else(|p| p.into_inner());
    *generation = generation.wrapping_add(1);
    changed.notify_all();
}

#[cfg(target_os = "macos")]
fn actionable_immediate_replacement(
    id: TerminalId,
    record: &Record,
    retry_at: &BTreeMap<TerminalId, Instant>,
) -> bool {
    if !needs_immediate_helper_replacement(record) || retry_at.contains_key(&id) {
        return false;
    }
    let handle = record.handle();
    if handle.is_close_only()
        || handle.confirmed_session_id().is_none()
        || handle.failure().is_some()
    {
        return false;
    }
    if handle.is_completed() {
        !has_ui_subscribers(record)
    } else {
        matches!(
            record.session().launch.provider,
            Provider::Claude | Provider::Antigravity
        )
    }
}

#[cfg(target_os = "macos")]
fn has_actionable_immediate_replacement(
    host: &SharedHost,
    retry_at: &BTreeMap<TerminalId, Instant>,
) -> bool {
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    state
        .chats
        .iter()
        .any(|(&id, record)| actionable_immediate_replacement(id, record, retry_at))
}

pub(in crate::host) fn start(host: &SharedHost) -> std::io::Result<()> {
    let host = Arc::downgrade(host);
    let mut sweep = Sweep::default();
    #[cfg(not(target_os = "macos"))]
    {
        service::periodic("cagents-provider-retirement", CHECK_INTERVAL, move || {
            let Some(host) = host.upgrade() else {
                return service::Next::Stop;
            };
            if host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .shutting_down()
            {
                return service::Next::Stop;
            }
            sweep.collect(&host, agent_execution::now());
            service::Next::Continue
        })?;
    }
    #[cfg(target_os = "macos")]
    {
        service::spawn("cagents-provider-retirement", CHECK_INTERVAL, move || {
            let (lock, changed) = &*WAKE;
            let observed = *lock.lock().unwrap_or_else(|p| p.into_inner());
            let Some(host) = host.upgrade() else {
                return service::Next::Stop;
            };
            if host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .shutting_down()
            {
                return service::Next::Stop;
            }
            sweep.collect(&host, agent_execution::now());
            let wait = if has_actionable_immediate_replacement(&host, &sweep.retry_at) {
                IMMEDIATE_REPLACEMENT_INTERVAL
            } else {
                CHECK_INTERVAL
            };
            let generation = lock.lock().unwrap_or_else(|p| p.into_inner());
            if *generation == observed {
                let _ = changed.wait_timeout(generation, wait);
            }
            service::Next::Continue
        })?;
    }
    Ok(())
}

/// When a provider idle since `finished_at` stops: at `due_at`, where its
/// latest request says, but never before it finished.
fn deadline(finished_at: u64, due_at: Option<u64>) -> u64 {
    due_at.map_or_else(
        || finished_at.saturating_add(UNKNOWN_CACHE_IDLE.as_millis() as u64),
        |due_at| due_at.max(finished_at),
    )
}

fn codex_due_at(requested_at: Option<u64>) -> Option<u64> {
    requested_at.map(|at| at.saturating_add(CODEX_IDLE.as_millis() as u64))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImmediateHelperReplacement {
    /// Follow the ordinary prompt-cache idle schedule.
    Normal,
    /// Pre-#11296 macOS helper has a live turn in flight; wait for it to finish.
    WaitForTurnEnd,
    /// Pre-#11296 macOS helper has no turn in flight; replace it immediately.
    ReplaceNow,
}

fn immediate_helper_replacement(
    record: &crate::daemon::holder_registry::Record,
    is_macos: bool,
    turn_active: bool,
) -> ImmediateHelperReplacement {
    if !record.predates_macos_watch_fix_on(is_macos) {
        return ImmediateHelperReplacement::Normal;
    }
    if turn_active {
        ImmediateHelperReplacement::WaitForTurnEnd
    } else {
        ImmediateHelperReplacement::ReplaceNow
    }
}

struct Candidate {
    id: TerminalId,
    instance: uuid::Uuid,
    provider: Provider,
    handle: Handle,
    generation: u64,
    finished_at: Option<u64>,
    outdated_actor: bool,
    replace_immediately: bool,
}

struct ExitedOutdated {
    id: TerminalId,
    instance: uuid::Uuid,
    handle: Handle,
}

fn idle_candidate(state: &HostState, id: TerminalId, record: &Record) -> Option<Candidate> {
    stoppable(state, id, record).filter(|candidate| candidate.handle.failure().is_none())
}

/// As [`idle_candidate`], also where the last thing asked of it failed, which
/// its chat goes on to show.
fn stoppable(state: &HostState, id: TerminalId, record: &Record) -> Option<Candidate> {
    let handle = &record.handle();
    let generation = handle.resident_generation();
    let outdated_actor = is_outdated_actor(record);
    let replace_immediately = handle.native_continuity().is_retained_actor()
        && handle.actor_identity().is_some_and(|identity| {
            immediate_helper_replacement(&identity.record, cfg!(target_os = "macos"), false)
                == ImmediateHelperReplacement::ReplaceNow
        });
    if !match record.session().launch.provider {
        Provider::Claude | Provider::Antigravity => true,
        Provider::Codex => cfg!(target_os = "linux") && record.session().owns_codex_listener(),
        _ => false,
    } || !can_stop(state, id, record)
        || (!outdated_actor && !handle.supports_provider_retirement())
        || handle.confirmed_session_id().is_none()
    {
        return None;
    }
    Some(Candidate {
        id,
        instance: record.execution_instance(),
        provider: record.session().launch.provider,
        handle: handle.clone(),
        generation,
        finished_at: handle.finished_at(),
        outdated_actor,
        replace_immediately,
    })
}

fn exited_outdated_candidate(
    state: &HostState,
    id: TerminalId,
    record: &Record,
) -> Option<ExitedOutdated> {
    let handle = &record.handle();
    if !is_outdated_actor(record)
        || !handle.is_completed()
        || handle.is_close_only()
        || has_ui_subscribers(record)
        || record.returning_terminal()
        || record.paired_terminal.is_some()
        || record
            .session()
            .terminal
            .as_ref()
            .is_some_and(|terminal| state.terminals.contains_key(&terminal.id))
        || state.chat_spawning.contains_key(&id)
        || state.native_actor_startups.contains_key(&id)
        || state.native_closing.contains_key(&id)
        || state.chat_handoffs.contains_key(&id)
        || state.chat_close_reservations.contains_key(&id)
        || input_waits(state, id, record)
        || handle.confirmed_session_id().is_none()
        || handle.failure().is_some()
    {
        return None;
    }
    Some(ExitedOutdated {
        id,
        instance: record.execution_instance(),
        handle: handle.clone(),
    })
}

impl Candidate {
    /// Whether the provider has been idle past its prompt cache, or Codex for
    /// [`CODEX_IDLE`]. A helper from
    /// another version waits as long as any other: after an update every helper
    /// is one, and stopping them all then would have every chat start its
    /// provider again for its next prompt.
    fn due(&self, state: &HostState, now: u64, observed_idle_at: u64) -> bool {
        if self.replace_immediately {
            return true;
        }
        let due_at = match self.provider {
            Provider::Claude => {
                let (activity, context_tokens) = self.handle.prompt_cache();
                state
                    .services
                    .prompt_cache()
                    .estimate(self.provider, None, None, activity, context_tokens)
                    .map(|cache| cache.expires_at())
            }
            Provider::Codex => codex_due_at(self.handle.prompt_cache().0.requested_at),
            Provider::Omp
            | Provider::Antigravity
            | Provider::Muse
            | Provider::OpenCode
            | Provider::Vibe => None,
        };
        now >= deadline(self.finished_at.unwrap_or(observed_idle_at), due_at)
    }
}

fn serving(state: &HostState) -> bool {
    !state.shutting_down() && state.startup_state() == crate::terminal_ipc::StartupState::Ready
}

#[derive(Default)]
struct Sweep {
    observed_idle: BTreeMap<TerminalId, (uuid::Uuid, u64)>,
    retry_at: BTreeMap<TerminalId, Instant>,
}

impl Sweep {
    fn collect(&mut self, host: &SharedHost, now: u64) {
        let gate = crate::host::client::control_gate(host);
        let tick = Instant::now();
        self.retry_at.retain(|_, retry| *retry > tick);
        let (candidates, exited_outdated, registry) = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            let Some(registry) = state
                .services
                .execution_registry()
                .filter(|_| serving(&state))
            else {
                self.observed_idle.clear();
                return;
            };
            let mut idle = BTreeMap::new();
            let mut candidates = Vec::new();
            let mut exited_outdated = Vec::new();
            for (&id, record) in &state.chats {
                if let Some(candidate) = idle_candidate(&state, id, record) {
                    // A provider which resumed an existing conversation may sit
                    // ready indefinitely without reporting a turn finish. Time
                    // its idle period from the first eligible sample instead.
                    let observed_idle_at = match self.observed_idle.get(&id) {
                        Some(&(instance, since)) if instance == candidate.instance => since,
                        _ => now,
                    };
                    if candidate.finished_at.is_none() {
                        idle.insert(id, (candidate.instance, observed_idle_at));
                    }
                    if !self.retry_at.contains_key(&id)
                        && candidate.due(&state, now, observed_idle_at)
                    {
                        candidates.push((candidate, observed_idle_at));
                    }
                } else if !self.retry_at.contains_key(&id)
                    && let Some(exited) = exited_outdated_candidate(&state, id, record)
                {
                    exited_outdated.push(exited);
                }
            }
            self.observed_idle = idle;
            (candidates, exited_outdated, registry)
        };
        for (candidate, observed_idle_at) in candidates {
            let Some(_control) = gate.try_shared() else {
                return;
            };
            if agent_execution::mailbox::defers_for_update(host)
                || account_lifecycle::ensure_idle(host).is_err()
            {
                return;
            }
            let id = candidate.id;
            let Some(retirement) =
                Retirement::reserve(host, &registry, candidate, now, observed_idle_at)
            else {
                continue;
            };
            if !retirement.close(host) {
                self.retry_at.insert(id, Instant::now() + RETRY_BACKOFF);
            }
        }
        for exited in exited_outdated {
            let Some(_control) = gate.try_shared() else {
                return;
            };
            if agent_execution::mailbox::defers_for_update(host)
                || account_lifecycle::ensure_idle(host).is_err()
            {
                return;
            }
            let id = exited.id;
            if !retire_exited_outdated(host, &registry, exited) {
                self.retry_at.insert(id, Instant::now() + RETRY_BACKOFF);
            }
        }
    }
}

/// How long an account's removal waits for the providers that rest there, and
/// how often it asks one again.
const REST_PATIENCE: Duration = Duration::from_secs(3);
const REST_RETRY: Duration = Duration::from_millis(100);

/// Stops the idle providers of the chats that `uses` picks, however short they
/// have been idle, as an account's removal asks. Each chat stays where it is,
/// and its next message opens it again. What works, or can't be opened again,
/// keeps running.
///
/// An idle Codex refuses at first: it stops only once it has said that no goal
/// would set it going again, and it is asked for that then. So those that
/// refuse are asked again for a while.
pub(in crate::host) fn rest_chats(host: &SharedHost, uses: impl Fn(&Session) -> bool) {
    /// Later than any chat's prompt cache is kept.
    const ALWAYS_DUE: u64 = u64::MAX;
    let gate = crate::host::client::control_gate(host);
    let until = Instant::now() + REST_PATIENCE;
    loop {
        let (candidates, registry) = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            let Some(registry) = state
                .services
                .execution_registry()
                .filter(|_| serving(&state))
            else {
                return;
            };
            let candidates: Vec<_> = state
                .chats
                .iter()
                .filter_map(|(&id, record)| {
                    // Only the current one names a conversation that was new here.
                    Some((
                        idle_candidate(&state, id, record)?,
                        record.current_session(),
                    ))
                })
                .collect();
            (candidates, registry)
        };
        let mut refused = false;
        // Whether a chat uses the account reads its folder, so not under the lock.
        for (candidate, _) in candidates.into_iter().filter(|(_, session)| uses(session)) {
            let Some(_control) = gate.try_shared() else {
                refused = true;
                break;
            };
            refused |= !Retirement::reserve(host, &registry, candidate, ALWAYS_DUE, 0)
                .is_some_and(|retirement| retirement.close(host));
        }
        if !refused || Instant::now() >= until {
            return;
        }
        std::thread::sleep(REST_RETRY);
    }
}

/// How often a wait for an idle close checks whether this daemon is parting.
const PARTING_CHECK: Duration = Duration::from_millis(20);

/// Lets a send that raced an idle close wait for its disposition without
/// holding the host lock or entering the provider's command queue.
#[derive(Default)]
pub(in crate::host) struct Completion {
    finished: Mutex<bool>,
    changed: Condvar,
}

impl Completion {
    pub(in crate::host) fn finish(&self) {
        *self.finished.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.changed.notify_all();
    }

    /// Wakes waiters so they recheck their stop condition without marking the
    /// close finished.
    pub(in crate::host) fn wake(&self) {
        drop(self.finished.lock().unwrap_or_else(|p| p.into_inner()));
        self.changed.notify_all();
    }

    pub(in crate::host) fn wait(&self, until: Instant, mut stop: impl FnMut() -> bool) -> bool {
        let mut finished = self.finished.lock().unwrap_or_else(|p| p.into_inner());
        while !*finished {
            if stop() {
                return false;
            }
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            // A condition variable wakes for completion, not gate changes.
            // Sample `stop` while waiting so parting ends the wait promptly
            // even when nothing wakes this condvar directly.
            finished = self
                .changed
                .wait_timeout(finished, remaining.min(PARTING_CHECK))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        true
    }
}

/// What became of a provider that is stopped for its agent's next run.
pub(in crate::host) enum Parking {
    Parked,
    /// Something is under way in its chat or waits there.
    Waits,
    /// It can't be stopped and leave a conversation to open again.
    Unsupported,
}

/// Whether the chat `source` of `agent` can be given its next run as it is,
/// while what its last turn left running goes on. The caller holds the agent's
/// gate, and neither the host nor the registry.
pub(in crate::host) fn rests_for_run(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    agent: crate::model::AgentId,
    source: &Session,
) -> Result<bool, String> {
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    if message_waits(&registry, agent, source.id)? {
        return Ok(false);
    }
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    Ok(serving(&state)
        && state.chats.get(&source.id).is_some_and(|record| {
            let handle = record.handle();
            handle.is_ready()
                && handle.continuity_loss().is_none()
                && at_rest(&state, source.id, record)
        }))
}

/// Whether a message of another agent's is on its way to the chat `id` of
/// `agent`.
fn message_waits(
    registry: &crate::host::model::Registry,
    agent: crate::model::AgentId,
    id: TerminalId,
) -> Result<bool, String> {
    if registry
        .agent_for_session(id)?
        .is_none_or(|bound| bound.id != agent)
    {
        return Err("The conversation changed before its next run".into());
    }
    let lineage = registry
        .session_lineage(id)?
        .unwrap_or(crate::agent_execution::Lineage(id));
    Ok(registry.pending_message_lineages()?.contains(&lineage)
        || registry.exact_feedback_waits(lineage, id)?)
}

/// Stops the provider of the chat `source` of `agent`, whose next run opens it
/// again, if nothing is under way there. The caller holds the agent's start
/// gate and shared control admission, and neither the host nor the registry.
pub(in crate::host) fn park_for_run(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    agent: crate::model::AgentId,
    source: &Session,
) -> Result<Parking, String> {
    let id = source.id;
    let retirement = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        if message_waits(&registry, agent, id)? {
            return Ok(Parking::Waits);
        }
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = state.chats.get(&id) else {
            return Ok(Parking::Waits);
        };
        let handle = record.handle();
        if !serving(&state) || !handle.is_ready() || !handle.is_idle() {
            return Ok(Parking::Waits);
        }
        let stops = match record.session().launch.provider {
            Provider::Claude | Provider::Antigravity => true,
            Provider::Codex => {
                record.session().owns_codex_listener()
                    && super::super::require_reproducible_codex_account(&record.session(), &handle)
                        .is_ok()
            }
            _ => false,
        };
        if !stops
            || !is_outdated_actor(record) && !handle.supports_provider_retirement()
            // Its helper takes nothing more, and what came of its last work may
            // be known only there.
            || handle.continuity_loss().is_some()
        {
            return Ok(Parking::Unsupported);
        }
        let Some(candidate) = stoppable(&state, id, record) else {
            return Ok(Parking::Waits);
        };
        let current = record.session();
        let Ok(fence) = Reservation::closing(host, &mut state, &current) else {
            return Ok(Parking::Waits);
        };
        state
            .retiring_providers
            .insert(id, Arc::new(Completion::default()));
        Retirement {
            candidate,
            // The person had a part in what it runs.
            interactive: true,
            fence,
        }
    };
    Ok(if retirement.close(host) {
        Parking::Parked
    } else {
        Parking::Waits
    })
}

struct Retirement {
    candidate: Candidate,
    interactive: bool,
    fence: Reservation,
}

impl Retirement {
    fn reserve(
        host: &SharedHost,
        registry: &agent_execution::SharedRegistry,
        candidate: Candidate,
        now: u64,
        observed_idle_at: u64,
    ) -> Option<Self> {
        let id = candidate.id;
        let (agent, pane) = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let agent = registry.agent_for_session(id).ok()?;
            let pane = if agent.is_none() {
                if candidate.outdated_actor {
                    registry.chat_pane_descriptor(id).ok()?
                } else {
                    Some(registry.chat_pane_descriptor(id).ok()??)
                }
            } else {
                None
            };
            (agent, pane)
        };
        if candidate.provider == Provider::Codex {
            let source = match agent.as_ref().and_then(|agent| agent.session.as_ref()) {
                Some(crate::agent_execution::HostedSession::Chat(source)) => source,
                _ => pane.as_ref()?,
            };
            if super::super::require_reproducible_codex_account(source, &candidate.handle).is_err()
            {
                return None;
            }
        }
        // A managed prompt can start without a window. Fence that path as
        // well as the composer admission shared by all panes.
        let agent = agent.map(|agent| agent.id);
        let gate = agent.map(|agent| agent_execution::start_gate(host, agent));
        let _starts = match gate.as_deref().map(agent_execution::begin_start) {
            Some(None) => return None,
            starts => starts.flatten(),
        };
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let waiting = registry.pending_message_lineages().ok()?;
        let lineage = registry
            .session_lineage(id)
            .ok()?
            .unwrap_or(crate::agent_execution::Lineage(id));
        if owes_nothing(&registry, id, &waiting) != Ok(agent)
            || (pane.is_some()
                && !candidate.outdated_actor
                && registry.chat_pane_descriptor(id).ok()? != pane)
            || (agent.is_none() && registry.lineage_agent(lineage).ok()?.is_some())
        {
            return None;
        }
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&id)?;
        if !serving(&state)
            || !record.handle().same_attachment(&candidate.handle)
            || (!candidate.outdated_actor
                && pane
                    .as_ref()
                    .is_some_and(|pane| *pane != record.current_session()))
            || !idle_candidate(&state, id, record).is_some_and(|current| {
                current.instance == candidate.instance
                    && current.generation == candidate.generation
                    && current.outdated_actor == candidate.outdated_actor
                    && current.due(&state, now, observed_idle_at)
            })
        {
            return None;
        }
        let source = record.session();
        let fence = Reservation::closing(host, &mut state, &source).ok()?;
        state
            .retiring_providers
            .insert(id, Arc::new(Completion::default()));
        let interactive = pane.is_some() || (candidate.outdated_actor && agent.is_none());
        Some(Self {
            candidate,
            interactive,
            fence,
        })
    }

    fn close(&self, host: &SharedHost) -> bool {
        let id = self.candidate.id;
        let detached = if self.interactive || self.candidate.provider == Provider::Codex {
            crate::daemon::owned_children::DetachedWork::Spare
        } else {
            agent_execution::detached_work_on_close(host, id)
        };
        let stopping = match DeliberateClose::record(host, id, CloseReason::IdleProvider) {
            Ok(stopping) => stopping,
            Err(error) => {
                tracing::warn!(chat = %id, %error, "an idle provider stays until its stop can be recorded");
                return false;
            }
        };
        let retired = super::stop_while_idle(
            id,
            &self.candidate.handle,
            self.candidate.generation,
            true,
            detached,
        )
        .map_err(chat::runtime::RetirementUnconfirmed::wait);
        if retired.is_err() {
            stopping.defer_until_settled();
        } else {
            drop(stopping);
        }
        match retired {
            Ok(true) => {
                if self.candidate.handle.provider_confirmed_stopped() {
                    agent_execution::note_interrupted_provider_ended(host, self.fence.source());
                }
                if self.candidate.outdated_actor {
                    match retained_actor::finish_outdated_exited_attachment(
                        host,
                        id,
                        &self.candidate.handle,
                        &self.fence,
                        detached,
                    ) {
                        Ok(true) => {
                            tracing::info!(
                                chat = %id,
                                provider = %self.candidate.provider.label(),
                                "rotated an idle outdated retained actor helper"
                            );
                        }
                        Ok(false) => {
                            tracing::info!(
                                chat = %id,
                                provider = %self.candidate.provider.label(),
                                "stopped an idle outdated provider; helper awaits subscriber detach"
                            );
                        }
                        Err(error) => {
                            tracing::debug!(
                                chat = %id,
                                %error,
                                "stopped idle outdated provider; helper retirement will retry"
                            );
                        }
                    }
                } else {
                    tracing::info!(
                        chat = %id,
                        provider = %self.candidate.provider.label(),
                        "retired an idle provider"
                    );
                }
                true
            }
            Ok(false) => false,
            Err(error) => {
                tracing::debug!(chat = %id, %error, "idle provider close was not confirmed");
                false
            }
        }
    }
}

fn retire_exited_outdated(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    candidate: ExitedOutdated,
) -> bool {
    let id = candidate.id;
    let agent = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let Ok(agent) = registry.agent_for_session(id) else {
            return false;
        };
        agent.map(|agent| agent.id)
    };
    let gate = agent.map(|agent| agent_execution::start_gate(host, agent));
    let _starts = match gate.as_deref().map(agent_execution::begin_start) {
        Some(None) => return false,
        starts => starts.flatten(),
    };
    let fence = {
        // Hold `registry` across `host.lock()` and `Reservation::closing`
        // (matching `Retirement::reserve`'s lock order `_starts -> registry -> host`)
        // so no agent or pending message can attach before the teardown fence.
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let Ok(waiting) = registry.pending_message_lineages() else {
            return false;
        };
        let Ok(lineage) = registry.session_lineage(id) else {
            return false;
        };
        let lineage = lineage.unwrap_or(crate::agent_execution::Lineage(id));
        if owes_nothing(&registry, id, &waiting) != Ok(agent)
            || (agent.is_none() && registry.lineage_agent(lineage).ok().flatten().is_some())
        {
            return false;
        }
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = state.chats.get(&id) else {
            return true;
        };
        if !serving(&state)
            || !record.handle().same_attachment(&candidate.handle)
            || !exited_outdated_candidate(&state, id, record)
                .is_some_and(|current| current.instance == candidate.instance)
        {
            return false;
        }
        let source = record.session();
        let Ok(fence) = Reservation::closing(host, &mut state, &source) else {
            return false;
        };
        state
            .retiring_providers
            .insert(id, Arc::new(Completion::default()));
        fence
    };
    let detached = if agent.is_none() {
        crate::daemon::owned_children::DetachedWork::Spare
    } else {
        agent_execution::detached_work_on_close(host, id)
    };
    let stopping = match DeliberateClose::record(host, id, CloseReason::IdleProvider) {
        Ok(stopping) => stopping,
        Err(error) => {
            tracing::warn!(chat = %id, %error, "an exited outdated helper stays until its stop can be recorded");
            return false;
        }
    };
    let retired = retained_actor::finish_outdated_exited_attachment(
        host,
        id,
        &candidate.handle,
        &fence,
        detached,
    );
    if retired.is_err() {
        stopping.defer_until_settled();
    } else {
        drop(stopping);
    }
    match retired {
        Ok(true) => {
            tracing::info!(chat = %id, "retired an already-stopped outdated retained actor helper");
            true
        }
        Ok(false) => false,
        Err(error) => {
            tracing::debug!(chat = %id, %error, "exited outdated helper retirement was not confirmed");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_execution::{Authority, Destination, Start, State, Submit};
    use agent_execution::tests::{confirmed_conversation, fixture, isolated_retained, settled};

    fn lease(host: &SharedHost) -> crate::daemon::HostLease {
        let proof = host.lock().unwrap().proof().clone();
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        crate::daemon::HostLease::acquire(&paths, &proof).unwrap()
    }

    fn notifications(host: &SharedHost) -> crate::host::notifications::Broker {
        let broker = crate::host::notifications::Broker::start(
            host,
            crate::notifications::Application::Cagents,
        )
        .unwrap();
        host.services().set_notifications(Some(broker.handle()));
        broker
    }

    /// Waits for chat `id` to be at rest, which it can be a moment after its run
    /// is recorded as finished.
    fn at_rest(host: &SharedHost, id: TerminalId) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while {
            let state = host.lock().unwrap();
            idle_candidate(&state, id, &state.chats[&id]).is_none()
        } {
            assert!(Instant::now() < deadline, "the conversation never rested");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Parks the provider of `handle` once the settings it confirmed settle.
    fn park_after_settings(host: &SharedHost, handle: &Handle) {
        let park_by = Instant::now() + Duration::from_secs(5);
        while !handle.is_completed() {
            // A snapshot can see setting replies before the daemon's
            // resident state and the helper's input journal settle. Each
            // test tick represents another collection after retry backoff.
            handle.refresh_retained_state().unwrap();
            Sweep::default().collect(host, u64::MAX);
            if !handle.is_completed() {
                assert!(
                    Instant::now() < park_by,
                    "the provider did not park after settings settled"
                );
                thread::sleep(Duration::from_millis(25));
            }
        }
        assert!(handle.provider_parked());
    }

    /// A time by which any idle provider is due.
    fn long_idle() -> u64 {
        agent_execution::now() + Duration::from_secs(24 * 60 * 60).as_millis() as u64
    }

    /// Sweeps until the outdated provider of chat `id` has stopped, as if it had
    /// been idle for long. The helper
    /// refuses a conversation that moved on since the daemon last read it, and
    /// the app then sweeps again later. One that doesn't answer is a failure.
    fn stop_outdated(host: &SharedHost, id: TerminalId, handle: &Handle) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut met = Vec::new();
        loop {
            let mut sweep = Sweep::default();
            let started = Instant::now();
            sweep.collect(host, long_idle());
            if handle.is_completed() {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "the helper gave no answer within its limit, after {met:?}"
            );
            let state = host.lock().unwrap();
            let found = if sweep.retry_at.contains_key(&id) {
                "its helper refused or failed"
            } else if idle_candidate(&state, id, &state.chats[&id]).is_none() {
                "it was not at rest"
            } else {
                "it came to rest during the sweep, or a start held it"
            };
            drop(state);
            if met.last().is_none_or(|(last, _)| *last != found) {
                met.push((found, started.elapsed()));
            }
            assert!(
                Instant::now() < deadline,
                "the outdated provider never stopped: {met:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn retires_at_cache_expiry_or_after_thirty_minutes_without_an_estimate() {
        let finished = 90_000;
        assert_eq!(deadline(finished, Some(300_000)), 300_000);
        assert_eq!(deadline(finished, Some(600_000)), 600_000);
        assert_eq!(deadline(finished, Some(60_000)), finished);
        assert_eq!(deadline(finished, None), finished + 30 * 60 * 1000);
    }

    #[test]
    fn an_idle_codex_stops_five_minutes_after_its_latest_request() {
        assert_eq!(codex_due_at(Some(60_000)), Some(360_000));
        assert_eq!(codex_due_at(None), None);
    }

    #[test]
    fn completion_wait_ends_promptly_when_stopped_or_finished() {
        use std::sync::atomic::{AtomicBool, Ordering};

        // Finishes normally before deadline.
        let completion = Arc::new(Completion::default());
        let waiter = Arc::clone(&completion);
        let handle =
            thread::spawn(move || waiter.wait(Instant::now() + Duration::from_secs(6), || false));
        thread::sleep(Duration::from_millis(10));
        completion.finish();
        assert!(handle.join().unwrap());

        // Already stopped returns immediately without waiting for `until`.
        let completion = Completion::default();
        let started = Instant::now();
        assert!(!completion.wait(started + Duration::from_secs(6), || true));
        assert!(started.elapsed() < Duration::from_secs(1));

        // Wakes promptly when `stop` becomes true and `wake` is called.
        let completion = Arc::new(Completion::default());
        let stopped = Arc::new(AtomicBool::new(false));
        let waiter = Arc::clone(&completion);
        let stop_flag = Arc::clone(&stopped);
        let handle = thread::spawn(move || {
            waiter.wait(Instant::now() + Duration::from_secs(6), || {
                stop_flag.load(Ordering::Acquire)
            })
        });
        thread::sleep(Duration::from_millis(10));
        let woken = Instant::now();
        stopped.store(true, Ordering::Release);
        completion.wake();
        assert!(!handle.join().unwrap());
        assert!(woken.elapsed() < Duration::from_secs(1));

        // Wakes promptly via `PARTING_CHECK` even if nothing calls `wake`.
        let completion = Arc::new(Completion::default());
        let stopped = Arc::new(AtomicBool::new(false));
        let waiter = Arc::clone(&completion);
        let stop_flag = Arc::clone(&stopped);
        let handle = thread::spawn(move || {
            waiter.wait(Instant::now() + Duration::from_secs(6), || {
                stop_flag.load(Ordering::Acquire)
            })
        });
        thread::sleep(Duration::from_millis(10));
        let woken = Instant::now();
        stopped.store(true, Ordering::Release);
        assert!(!handle.join().unwrap());
        assert!(woken.elapsed() < Duration::from_secs(1));

        // A `wake` while `stop` stays false does not cut the wait short.
        let completion = Arc::new(Completion::default());
        let finished = Arc::new(AtomicBool::new(false));
        let waiter = Arc::clone(&completion);
        let finished_check = Arc::clone(&finished);
        let handle = thread::spawn(move || {
            let result = waiter.wait(Instant::now() + Duration::from_secs(6), || false);
            (result, finished_check.load(Ordering::Acquire))
        });
        thread::sleep(Duration::from_millis(10));
        completion.wake();
        thread::sleep(Duration::from_millis(40));
        finished.store(true, Ordering::Release);
        completion.finish();
        assert_eq!(handle.join().unwrap(), (true, true));
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn an_ordinary_saved_pane_parks_and_queued_work_can_reopen_it() {
        use crate::{
            model::{CardId, CardKind},
            terminal_ipc::PaneChatStart,
            workspace_model::{
                ModelEdit,
                views::{Change, Pane, Scope},
            },
        };

        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let client = 17;
        {
            let mut state = host.lock().unwrap();
            state.register_client(client);
            state.services.set_chat_deliveries(Some(Arc::new(
                chat::runtime::Deliveries::in_memory().unwrap(),
            )));
        }
        let Destination::New(spec) = request.destination else {
            unreachable!();
        };
        let draft = chat::fresh_session(
            Provider::Claude,
            TerminalId::new(),
            spec.target.directory.clone(),
            &crate::account::Account::system(Provider::Claude),
        )
        .unwrap();
        let card = CardId::new();
        let scope = Scope::Worktree {
            repository: spec.target.repository,
            path: spec.target.directory,
        };
        let registry = agent_execution::registry(&host).unwrap();
        let mut store = registry.lock().unwrap();
        store
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![Pane {
                    id: card,
                    title: "Ordinary pane".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 0.5,
                    kind: CardKind::Chat(draft.clone()),
                    scope: None,
                }],
                closed: vec![],
            })
            .unwrap();
        let identity = store.model().unwrap().identity;
        drop(store);
        let call = |request| crate::host::chat::process(&host, client, request);
        let ServerResponse::ChatAttached { session, .. } = call(ClientRequest::ChatStartInPane {
            pane: PaneChatStart {
                registry: identity,
                card,
                source: draft.clone(),
                allow_local: false,
            },
            session: Session {
                id: TerminalId::new(),
                ..draft
            },
            execution_environment: Default::default(),
        })
        .unwrap() else {
            panic!("first Send did not start its pane");
        };
        let handle = host.lock().unwrap().chats[&session.id].handle();
        agent_execution::tests::eventually(
            || handle.is_ready(),
            "first provider did not become ready",
        );
        let send = |id, text: &str| {
            call(ClientRequest::ChatDeliver {
                chat_id: id,
                command: chat::Command::Prompt {
                    text: text.into(),
                    attachments: Vec::new(),
                    mode: chat::PromptMode::Send,
                },
                delivery: chat::DeliveryKey::new_v4(),
            })
        };
        send(session.id, "Review the ordinary pane").unwrap();
        agent_execution::tests::eventually(
            || handle.finished_at().is_some() && handle.confirmed_session_id().is_some(),
            "first turn did not finish",
        );
        let source = host.lock().unwrap().chats[&session.id].current_session();
        agent_execution::tests::save_confirmed_claude_history(
            &path,
            source.launch.session_id.as_deref().unwrap(),
            "Review the ordinary pane",
        );
        let view = registry
            .lock()
            .unwrap()
            .view_snapshot(&scope)
            .unwrap()
            .0
            .unwrap();
        let before = view.panes[0].clone();
        let mut pane = before.clone();
        pane.kind = CardKind::Chat(source.clone());
        crate::host::workspace::edit(
            &host,
            client,
            ModelEdit::ChangeView {
                scope,
                expected_revision: view.revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Update { before, pane },
            },
        )
        .unwrap();
        assert!(
            registry
                .lock()
                .unwrap()
                .agent_for_session(source.id)
                .unwrap()
                .is_none()
        );
        agent_execution::tests::eventually(
            || {
                Sweep::default().collect(&host, u64::MAX);
                handle.provider_parked()
            },
            "the persisted ordinary pane's provider did not park",
        );
        // Linked devices watching the parked chat or session list must be
        // notified when reopening retires the old half, and the saved pane
        // must move to the successor so other windows follow it.
        let conversation_watcher = host.lock().unwrap().register_client(19);
        let sessions_watcher = host.lock().unwrap().register_client(20);
        let conversation_topic = crate::terminal_ipc::MobileWatch::Conversation(source.id);
        let sessions_topic = crate::terminal_ipc::MobileWatch::Sessions;
        crate::host::chat::process(
            &host,
            19,
            ClientRequest::ChatAttach {
                session: source.clone(),
            },
        )
        .unwrap();
        host.lock()
            .unwrap()
            .watch_mobile(19, conversation_topic)
            .unwrap();
        host.lock()
            .unwrap()
            .watch_mobile(20, sessions_topic)
            .unwrap();
        let (successor, replacement) = agent_execution::reopen_parked(&host, source.id, &handle)
            .unwrap()
            .expect("queued work must be able to reopen the ordinary pane");
        assert!(
            !host.lock().unwrap().chats.contains_key(&source.id),
            "reopening an ordinary parked pane must retire its superseded parked predecessor"
        );
        conversation_watcher.close_after_drain();
        sessions_watcher.close_after_drain();
        assert!(
            std::iter::from_fn(|| conversation_watcher.pop()).any(|frame| matches!(
                frame.into_message(),
                ServerMessage::MobileChanged { topic } if topic == conversation_topic
            )),
            "retiring the superseded parked half must wake linked devices watching it"
        );
        assert!(
            std::iter::from_fn(|| sessions_watcher.pop()).any(|frame| matches!(
                frame.into_message(),
                ServerMessage::MobileChanged { topic } if topic == sessions_topic
            )),
            "retiring the superseded parked half must refresh linked-device session lists"
        );
        assert_eq!(replacement.confirmed_session_id(), source.launch.session_id);
        assert!(
            registry
                .lock()
                .unwrap()
                .chat_pane_descriptor(source.id)
                .unwrap()
                .is_none(),
            "the saved pane must no longer point at the retired half"
        );
        assert!(
            registry
                .lock()
                .unwrap()
                .chat_pane_descriptor(successor)
                .unwrap()
                .is_some(),
            "the saved pane must point at the live successor so other windows follow it"
        );
        let reopened = host.lock().unwrap().chats[&successor].current_session();
        call(ClientRequest::ChatAttach { session: reopened }).unwrap();
        send(successor, "Continue the ordinary pane").unwrap();
        agent_execution::tests::eventually(
            || replacement.finished_at().is_some(),
            "the resumed pane did not finish the follow-up",
        );
        assert_eq!(
            std::fs::read_to_string(path.parent().unwrap().join("prompts")).unwrap(),
            "prompt\nprompt\n",
        );

        // The next time this ordinary pane stops, a failed phone start leaves
        // its watch in place. A window can then resume it without leaving the
        // stopped record behind.
        send(successor, "EXIT_NOW").unwrap();
        agent_execution::tests::eventually(
            || replacement.is_completed(),
            "the ordinary pane's agent never ended",
        );
        let ended = host.lock().unwrap().chats[&successor].current_session();
        let phone = 21;
        let _watcher = host.lock().unwrap().register_client(phone);
        crate::host::chat::process(
            &host,
            phone,
            ClientRequest::ChatAttach {
                session: ended.clone(),
            },
        )
        .unwrap();
        host.lock()
            .unwrap()
            .watch_mobile(
                phone,
                crate::terminal_ipc::MobileWatch::Conversation(successor),
            )
            .unwrap();
        let refusal = path.parent().unwrap().join("refuse-start-once");
        std::fs::write(&refusal, "").unwrap();
        assert!(
            agent_execution::resume_ended(
                &host,
                successor,
                ended.launch.session_id.as_deref().unwrap()
            )
            .is_err()
        );
        assert!(
            !refusal.exists(),
            "the start must have reached the provider"
        );
        assert!(host.watchers().mobile_follows(successor));
        let ServerResponse::ChatResumePrepared { session } =
            call(ClientRequest::ChatPrepareResume { source: ended }).unwrap()
        else {
            panic!("the window could not prepare the stopped chat");
        };
        let ServerResponse::ChatAttached { session, .. } = call(ClientRequest::ChatStart {
            session,
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        })
        .unwrap() else {
            panic!("the window could not reopen the stopped chat");
        };
        assert_ne!(session.id, successor);
        assert!(!host.lock().unwrap().chats.contains_key(&successor));
        assert!(!host.watchers().mobile_follows(successor));
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn mailbox_reopens_paned_half_when_older_paneless_parked_half_comes_first() {
        use crate::{
            agent_execution::mailbox::{Message, Party, Seal, State as MailState},
            model::{CardId, CardKind, MessageId},
            terminal_ipc::PaneChatStart,
            workspace_model::{
                ModelEdit,
                views::{Change, Pane, Scope},
            },
        };

        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let client = 19;
        let registry = agent_execution::registry(&host).unwrap();
        {
            let frames = Arc::new(registry.lock().unwrap().open_delivered_frames().unwrap());
            let mut state = host.lock().unwrap();
            state.register_client(client);
            state.services.set_chat_deliveries(Some(Arc::new(
                chat::runtime::Deliveries::in_memory().unwrap(),
            )));
            state
                .services
                .set_mailbox_seal(Some(Arc::new(Seal::new([9; 32]))));
            state.services.set_delivered_frames(Some(frames));
        }
        let Destination::New(spec) = request.destination else {
            unreachable!();
        };
        let older_id: TerminalId = "00000001-0000-4000-8000-000000000001".parse().unwrap();
        let paned_id: TerminalId = "ffffffff-0000-4000-8000-000000000002".parse().unwrap();
        let draft = chat::fresh_session(
            Provider::Claude,
            paned_id,
            spec.target.directory.clone(),
            &crate::account::Account::system(Provider::Claude),
        )
        .unwrap();
        let card = CardId::new();
        let scope = Scope::Worktree {
            repository: spec.target.repository,
            path: spec.target.directory,
        };
        let mut store = registry.lock().unwrap();
        let lineage = store
            .succeed(paned_id, older_id, None, |_| false)
            .unwrap()
            .lineage;
        assert_eq!(lineage, crate::agent_execution::Lineage(older_id));
        store
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![Pane {
                    id: card,
                    title: "Ordinary pane".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 0.5,
                    kind: CardKind::Chat(draft.clone()),
                    scope: None,
                }],
                closed: vec![],
            })
            .unwrap();
        let identity = store.model().unwrap().identity;
        drop(store);
        let call = |request| crate::host::chat::process(&host, client, request);
        let ServerResponse::ChatAttached { session, .. } = call(ClientRequest::ChatStartInPane {
            pane: PaneChatStart {
                registry: identity,
                card,
                source: draft.clone(),
                allow_local: false,
            },
            session: draft,
            execution_environment: Default::default(),
        })
        .unwrap() else {
            panic!("first Send did not start its pane");
        };
        assert_eq!(session.id, paned_id);
        let handle = host.lock().unwrap().chats[&paned_id].handle();
        agent_execution::tests::eventually(
            || handle.is_ready(),
            "first provider did not become ready",
        );
        call(ClientRequest::ChatDeliver {
            chat_id: paned_id,
            command: chat::Command::Prompt {
                text: "Start ordinary pane".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            },
            delivery: chat::DeliveryKey::new_v4(),
        })
        .unwrap();
        agent_execution::tests::eventually(
            || handle.finished_at().is_some() && handle.confirmed_session_id().is_some(),
            "first turn did not finish",
        );
        let source = host.lock().unwrap().chats[&paned_id].current_session();
        agent_execution::tests::save_confirmed_claude_history(
            &path,
            source.launch.session_id.as_deref().unwrap(),
            "Start ordinary pane",
        );
        let view = registry
            .lock()
            .unwrap()
            .view_snapshot(&scope)
            .unwrap()
            .0
            .unwrap();
        let before = view.panes[0].clone();
        let mut pane = before.clone();
        pane.kind = CardKind::Chat(source.clone());
        crate::host::workspace::edit(
            &host,
            client,
            ModelEdit::ChangeView {
                scope,
                expected_revision: view.revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Update { before, pane },
            },
        )
        .unwrap();
        agent_execution::tests::eventually(
            || {
                Sweep::default().collect(&host, u64::MAX);
                handle.provider_parked()
            },
            "the persisted ordinary pane's provider did not park",
        );

        // Place an older pane-less parked half in the same lineage with a
        // smaller UUID so it comes first in `live_availabilities()`.
        let older_snapshot = chat::Snapshot {
            exited: true,
            provider_parked: true,
            session_id: source.launch.session_id.clone(),
            ..chat::Snapshot::default()
        };
        let older_handle = chat::runtime::Handle::fixture_ended_showing(older_snapshot, None);
        let older_session = Session {
            id: older_id,
            ..source.clone()
        };
        let older_stream = crate::host::chat::presentation::ChatStream::shared(
            older_handle,
            uuid::Uuid::new_v4(),
            &older_session,
            Default::default(),
            Default::default(),
        );
        host.lock().unwrap().chats.insert(
            older_id,
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: true,
                stream: older_stream,
            },
        );
        let live_order: Vec<TerminalId> = host
            .chat_presentation()
            .live_availabilities()
            .into_iter()
            .map(|(id, ..)| id)
            .collect();
        assert_eq!(live_order, vec![older_id, paned_id]);

        let courier = agent_execution::mailbox::Courier::start(&host).unwrap();
        let message_id = MessageId::new();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        registry
            .lock()
            .unwrap()
            .post_message(&Message {
                id: message_id,
                from: Party {
                    lineage: Some(crate::agent_execution::Lineage(TerminalId::new())),
                    ..Party::user()
                },
                to: Party {
                    lineage: Some(lineage),
                    ..Party::user()
                },
                reply_to: None,
                body: "Reach the open half".into(),
                wait_until_ms: None,
                state: MailState::Pending,
                created_ms: now_ms,
            })
            .unwrap();
        agent_execution::mailbox::wake(&host);
        agent_execution::tests::eventually(
            || {
                registry
                    .lock()
                    .unwrap()
                    .message(message_id)
                    .unwrap()
                    .is_some_and(|message| message.state == MailState::Delivered)
            },
            "message did not reopen the paned half and arrive",
        );
        {
            let state = host.lock().unwrap();
            assert!(
                !state.chats.contains_key(&older_id),
                "older pane-less parked half must be retired once the successor runs"
            );
            assert!(
                !state.chats.contains_key(&paned_id),
                "superseded parked half must be retired once the successor runs"
            );
        }
        drop(courier);
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    /// Codex is asked for its goal only when it is told to stop, so its first
    /// answer is no. A removal asks once, and mustn't be refused for that.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_idle_codex_rests_for_the_removal_of_its_account() {
        if agent_execution::tests::isolated(
            "host::chat::capacity::provider_retirement::tests::an_idle_codex_rests_for_the_removal_of_its_account",
        )
        .is_some()
        {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let (_, source, handle) = codex_agent(&host, request, path.parent().unwrap());
        at_rest(&host, source.id);

        rest_chats(&host, |_| false);
        assert!(!handle.provider_parked(), "it runs on another account");
        rest_chats(&host, |session| session.id == source.id);
        assert!(handle.provider_parked());
        assert!(!handle.owns_work(), "nothing there keeps the account");
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_parked_codex_successor_keeps_its_account_when_the_window_selects_another() {
        parked_codex_account(
            "a_parked_codex_successor_keeps_its_account_when_the_window_selects_another",
            false,
            Meanwhile::Nothing,
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_parked_codex_reopens_after_explicit_prepare_on_the_replacement_daemon() {
        parked_codex_account(
            "a_parked_codex_reopens_after_explicit_prepare_on_the_replacement_daemon",
            true,
            Meanwhile::Nothing,
        );
    }

    /// The mode it was parked in came from the project's own file.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_parked_codex_reopens_in_the_persons_own_mode_once_its_project_is_off() {
        parked_codex_account(
            "a_parked_codex_reopens_in_the_persons_own_mode_once_its_project_is_off",
            false,
            Meanwhile::ProjectOff,
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_parked_codex_reopens_on_the_replacement_daemon_once_its_project_is_off() {
        parked_codex_account(
            "a_parked_codex_reopens_on_the_replacement_daemon_once_its_project_is_off",
            true,
            Meanwhile::ProjectOff,
        );
    }

    /// Codex restores the sandbox a thread was saved with, the project's
    /// network access with it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_parked_codex_reopens_without_the_network_of_a_project_that_is_off() {
        parked_codex_account(
            "a_parked_codex_reopens_without_the_network_of_a_project_that_is_off",
            false,
            Meanwhile::ProjectWithNetworkOff,
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_parked_codex_reopens_on_the_replacement_daemon_without_the_projects_network() {
        parked_codex_account(
            "a_parked_codex_reopens_on_the_replacement_daemon_without_the_projects_network",
            true,
            Meanwhile::ProjectWithNetworkOff,
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_parked_codex_that_stays_shut_opens_from_resume_once_it_is_closed() {
        parked_codex_account(
            "a_parked_codex_that_stays_shut_opens_from_resume_once_it_is_closed",
            false,
            Meanwhile::OpensLooser,
        );
    }

    /// What happens while a Codex chat is parked.
    #[cfg(target_os = "linux")]
    #[derive(Clone, Copy, PartialEq)]
    enum Meanwhile {
        Nothing,
        /// The project's file allows more than the person's own mode, and they
        /// turn the project off.
        ProjectOff,
        /// The same where the project lets commands use the network.
        ProjectWithNetworkOff,
        /// Codex comes to open it with full access, whatever it is told.
        OpensLooser,
    }

    /// The thread of this process's one test, which no other test's Codex has:
    /// a daemon looks through every process for one that still writes to the
    /// thread it opens again.
    #[cfg(target_os = "linux")]
    fn codex_thread() -> &'static str {
        static THREAD: std::sync::LazyLock<String> =
            std::sync::LazyLock::new(|| uuid::Uuid::new_v4().to_string());
        &THREAD
    }

    /// An idle Codex agent on the fixture server, in [`codex_thread`], that
    /// has finished its first run.
    #[cfg(target_os = "linux")]
    fn codex_agent(
        host: &SharedHost,
        request: Submit,
        root: &std::path::Path,
    ) -> (crate::model::AgentId, chat::Session, Handle) {
        codex_agent_of(host, &Authority::default(), request, root)
    }

    /// A Codex whose turns end at once with "Done.".
    #[cfg(target_os = "linux")]
    fn install_idle_codex(root: &std::path::Path) {
        let home = root.join("home/.codex");
        agent_execution::tests::install_codex(root);
        std::fs::write(
            home.join("fixture-turn.json"),
            serde_json::json!({
                "threadId": codex_thread(), "name": "Idle Codex", "items": [], "answer": "Done.",
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(home.join("fixture-idle-goal.json"), "null").unwrap();
        std::fs::write(home.join("fixture-rollouts"), "").unwrap();
        std::fs::write(home.join("fixture-resume-audit"), "").unwrap();
    }

    /// The same, started by whoever `owner` stands for.
    #[cfg(target_os = "linux")]
    fn codex_agent_of(
        host: &SharedHost,
        owner: &Authority,
        mut request: Submit,
        root: &std::path::Path,
    ) -> (crate::model::AgentId, chat::Session, Handle) {
        use crate::agent_execution::HostedSession;

        install_idle_codex(root);
        let thread = codex_thread();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!();
        };
        spec.provider = Provider::Codex;
        let accepted = agent_execution::submit(host, owner, request).unwrap();
        let run = settled(host, accepted.run.id);
        assert_eq!(
            run.state,
            State::Succeeded,
            "{run:?}\n{}",
            std::fs::read_to_string(root.join("codex.stderr")).unwrap_or_default()
        );
        let agent = agent_execution::registry(host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap();
        let Some(HostedSession::Chat(bound)) = agent.session else {
            panic!("Codex did not start a native chat");
        };
        let (source, handle) = {
            let state = host.lock().unwrap();
            let record = &state.chats[&bound.id];
            (record.current_session(), record.handle())
        };
        assert_eq!(handle.confirmed_session_id().as_deref(), Some(thread));
        super::super::require_reproducible_codex_account(&source, &handle).unwrap();
        (accepted.agent.id, source, handle)
    }

    /// A message, a press and `cagents resume` all wait for proof that the old
    /// server is gone, and the next one must take up the same permissions.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_crashed_codex_reopens_once_its_owner_is_gone_with_the_same_permissions() {
        use crate::daemon::holder_registry::{self as registry, Kind};
        use crate::host::chat::{CrashResume, crash_resume, resumes_after_stop};

        struct Stopped(i32);
        impl Drop for Stopped {
            fn drop(&mut self) {
                unsafe { libc::kill(self.0, libc::SIGKILL) };
            }
        }

        if agent_execution::tests::isolated("host::chat::capacity::provider_retirement::tests::a_crashed_codex_reopens_once_its_owner_is_gone_with_the_same_permissions").is_some() {
            return;
        }
        let (host, request, path) = fixture();
        let host_lease = lease(&host);
        let broker = notifications(&host);
        let root = path.parent().unwrap();
        let home = root.join("home/.codex");
        let (_, source, handle) = codex_agent(&host, request, root);
        let current = || host.lock().unwrap().chats[&source.id].current_session();
        let resume = || {
            crate::host::chat::process(
                &host,
                17,
                ClientRequest::ChatResumeDirect {
                    source: current(),
                    execution_environment: Default::default(),
                },
            )
        };
        let resumed = || std::fs::read_to_string(home.join("fixture-resume-audit")).unwrap();
        assert_eq!(crash_resume(&host, &current()), None);

        // The server is gone, but what owned it can't say so yet.
        let owner = registry::recovery_candidate(
            &registry::socket(&registry::directory(Kind::Native).unwrap(), source.id),
            Kind::Native,
        )
        .unwrap()
        .unwrap();
        let holder = Stopped(owner.holder.pid);
        unsafe {
            libc::kill(owner.holder.pid, libc::SIGSTOP);
            libc::kill(owner.root.pid, libc::SIGKILL);
        }
        // Saying why it stopped waits for that owner, which takes longer than
        // this test does.
        agent_execution::tests::eventually(
            || owner.root.exited() && handle.worker_stopped(),
            "the chat did not notice that its server crashed",
        );
        handle.settle_lost_native_owner();
        assert_eq!(crash_resume(&host, &current()), None);
        assert_eq!(resumes_after_stop(&host, source.id), None);
        assert!(resume().is_err());
        assert_eq!(resumed(), "");
        assert!(!owner.holder.exited());

        drop(holder);
        agent_execution::tests::eventually(
            || {
                handle.settle_lost_native_owner();
                crash_resume(&host, &current()) == Some(CrashResume::Ready)
            },
            "the crashed chat never became ready to reopen",
        );
        assert_eq!(resumes_after_stop(&host, source.id), Some(true));

        // The next server doesn't open the thread.
        let refused = home.join("fixture-refuse-thread-resume");
        std::fs::write(&refused, "").unwrap();
        assert!(resume().is_err());
        assert!(
            host.lock().unwrap().chats[&source.id]
                .handle()
                .same_actor(&handle)
        );
        std::fs::remove_file(refused).unwrap();
        // That was the one start a message gets after this crash.
        agent_execution::tests::eventually(
            || crash_resume(&host, &current()) == Some(CrashResume::Repeated),
            "the failed attempt was not counted",
        );

        let ServerResponse::ChatAttached { session, snapshot } = resume().unwrap() else {
            panic!("the crashed Codex chat did not reopen");
        };
        assert_eq!(session.id, source.id);
        assert!(!snapshot.exited);
        let successor = host.lock().unwrap().chats[&source.id].handle();
        assert!(!successor.same_actor(&handle));
        assert_eq!(
            successor.confirmed_session_id().as_deref(),
            Some(codex_thread())
        );
        assert_eq!(resumed(), format!("{}\n", codex_thread()));
        // The daemon waits for chats that somebody still holds.
        drop(handle);
        crate::host::finish_chat_shutdown(&host).unwrap();
        drop(broker);
        drop(host_lease);
    }

    /// A chat that was never used opens under the ID it has, and gets a thread
    /// of another once something begins in it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_chat_never_used_is_kept_across_daemons_only_once_its_thread_is_started() {
        if agent_execution::tests::isolated("host::chat::capacity::provider_retirement::tests::a_chat_never_used_is_kept_across_daemons_only_once_its_thread_is_started").is_some() {
            return;
        }
        const UNUSED: &str = "72200000-2222-4222-8222-222222222222";
        const STARTED: &str = "72200000-3333-4333-8333-333333333333";
        let (host, request, path) = fixture();
        let host_lease = lease(&host);
        let broker = notifications(&host);
        let root = path.parent().unwrap();
        let (_, source, _) = codex_agent(&host, request, root);
        std::fs::write(
            root.join("home/.codex/fixture-turn.json"),
            serde_json::json!({"threadId":STARTED,"name":"New Codex","items":[],"answer":"Done."})
                .to_string(),
        )
        .unwrap();
        let mut unused = chat::Session {
            id: TerminalId::new(),
            proof: None,
            native_continuity: Default::default(),
            owned_codex_listener: None,
            ..source
        };
        unused.launch.session_id = Some(UNUSED.into());
        unused.launch.recipe.arguments = ["resume", UNUSED, "--yolo"].map(String::from).into();
        host.lock().unwrap().register_client(17);
        let ServerResponse::ChatAttached { session, .. } =
            crate::host::chat::start(&host, 17, unused, None, false, None, Default::default())
                .unwrap()
        else {
            panic!("the chat that was never used did not open");
        };
        let handle = host.lock().unwrap().chats[&session.id].handle();
        let durable = || {
            matches!(
                handle.native_continuity(),
                chat::NativeContinuity::Durable { .. }
            )
        };
        // Codex is ready before it has opened the conversation.
        agent_execution::tests::eventually(
            || {
                handle.is_ready()
                    && handle.confirmed_session_id().as_deref() == Some(UNUSED)
                    && handle.permission_mode().as_deref() == Some("yolo")
            },
            "the chat that was never used did not open under its own ID and mode",
        );
        assert!(!durable());

        handle
            .command(chat::Command::Prompt {
                text: "Begin".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            })
            .unwrap();
        agent_execution::tests::eventually(
            || handle.finished_at().is_some() && durable(),
            "the first message did not start the chat's thread",
        );
        assert_eq!(handle.failure(), None);
        assert_eq!(handle.confirmed_session_id().as_deref(), Some(STARTED));
        assert_eq!(handle.permission_mode().as_deref(), Some("yolo"));
        crate::host::finish_chat_shutdown(&host).unwrap();
        drop(broker);
        drop(host_lease);
    }

    /// Kills the server of `source`'s chat, and waits until the chat can be
    /// resumed as `then` says.
    #[cfg(target_os = "linux")]
    fn crash_codex(
        host: &SharedHost,
        source: &chat::Session,
        handle: &Handle,
        then: &crate::host::chat::CrashResume,
    ) {
        use crate::daemon::holder_registry::{self as registry, Kind};

        let owner = registry::recovery_candidate(
            &registry::socket(&registry::directory(Kind::Native).unwrap(), source.id),
            Kind::Native,
        )
        .unwrap()
        .unwrap();
        unsafe { libc::kill(owner.root.pid, libc::SIGKILL) };
        agent_execution::tests::eventually(
            || {
                handle.settle_lost_native_owner();
                let current = host.lock().unwrap().chats[&source.id].current_session();
                crate::host::chat::crash_resume(host, &current).as_ref() == Some(then)
            },
            "the crashed chat never became ready to reopen",
        );
    }

    /// Queues `texts` behind a turn that is still going when Codex crashes.
    #[cfg(target_os = "linux")]
    fn queue_messages(handle: &Handle, root: &std::path::Path, texts: &[&str]) {
        std::fs::write(root.join("home/.codex/fixture-turn-pause"), "60").unwrap();
        let queued = texts.iter().map(|text| (*text, chat::PromptMode::Queue));
        for (text, mode) in std::iter::once(("Fix the test", chat::PromptMode::Send)).chain(queued)
        {
            handle
                .command(chat::Command::Prompt {
                    text: text.into(),
                    attachments: Vec::new(),
                    mode,
                })
                .unwrap();
        }
        agent_execution::tests::eventually(
            || {
                handle
                    .snapshot(None)
                    .is_some_and(|snapshot| snapshot.queued_messages.len() == texts.len())
            },
            "the messages were not queued",
        );
    }

    /// Its history would run what is queued, so the way there says so.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_crashed_codex_that_cannot_reopen_says_that_its_queue_will_run() {
        use crate::host::chat::CrashResume;

        if agent_execution::tests::isolated("host::chat::capacity::provider_retirement::tests::a_crashed_codex_that_cannot_reopen_says_that_its_queue_will_run").is_some() {
            return;
        }
        let (host, request, path) = fixture();
        let host_lease = lease(&host);
        let broker = notifications(&host);
        let root = path.parent().unwrap();
        std::fs::write(root.join("home/.codex/fixture-queue.json"), "[]").unwrap();
        let (_, source, handle) = codex_agent(&host, request, root);
        queue_messages(&handle, root, &["Then update the docs"]);
        // An account move still owes the conversation another mode.
        {
            let registry = agent_execution::registry(&host).unwrap();
            let mut registry = registry.lock().unwrap();
            registry
                .save_owed_modes(&[(codex_thread().to_owned(), "yolo".to_owned())].into())
                .unwrap();
            host.services().owed_modes().load(&registry).unwrap();
        }
        crash_codex(
            &host,
            &source,
            &handle,
            &CrashResume::Refused("Codex stopped, and this chat can't start it again. Close the chat, then reopen it with Resume chat in the new tab (+) menu; Codex then runs the messages still queued in it".into()),
        );
        crate::host::finish_chat_shutdown(&host).unwrap();
        drop(broker);
        drop(host_lease);
    }

    /// The next server has forgotten the mode chosen in the chat, and the
    /// account's config allows more in it than the chat had.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_crashed_codex_reopens_in_the_mode_chosen_in_the_chat() {
        use crate::host::chat::CrashResume;

        if agent_execution::tests::isolated("host::chat::capacity::provider_retirement::tests::a_crashed_codex_reopens_in_the_mode_chosen_in_the_chat").is_some() {
            return;
        }
        let (host, request, path) = fixture();
        let host_lease = lease(&host);
        let broker = notifications(&host);
        let root = path.parent().unwrap();
        std::fs::write(
            root.join("home/.codex/fixture-permissions.json"),
            r#"{"approvalPolicy":"on-request","sandbox":{"type":"readOnly"},"forgetsPermissions":true,
                "sandbox_workspace_write":{"network_access":true,"writable_roots":["/srv/shared"]}}"#,
        )
        .unwrap();
        let (_, source, handle) = codex_agent(&host, request, root);
        at_rest(&host, source.id);
        assert_eq!(handle.permission_mode().as_deref(), Some("readOnly"));
        handle
            .command(chat::Command::SetPermissionMode {
                mode: "workspaceWrite".into(),
            })
            .unwrap();
        agent_execution::tests::eventually(
            || handle.permission_mode().as_deref() == Some("workspaceWrite"),
            "Codex did not take the chosen mode",
        );
        crash_codex(&host, &source, &handle, &CrashResume::Ready);

        let current = host.lock().unwrap().chats[&source.id].current_session();
        let ServerResponse::ChatAttached { snapshot, .. } = crate::host::chat::process(
            &host,
            17,
            ClientRequest::ChatResumeDirect {
                source: current,
                execution_environment: Default::default(),
            },
        )
        .unwrap() else {
            panic!("the crashed Codex chat did not reopen");
        };
        assert!(!snapshot.exited);
        assert_eq!(snapshot.permission_mode.as_deref(), Some("workspaceWrite"));
        // The daemon waits for chats that somebody still holds.
        drop(handle);
        crate::host::finish_chat_shutdown(&host).unwrap();
        drop(broker);
        drop(host_lease);
    }

    /// The person chooses `mode` for the chat of `handle`, past what admits a
    /// window's command.
    #[cfg(target_os = "linux")]
    fn choose_mode(host: &SharedHost, chat: TerminalId, handle: &Handle, mode: &str) {
        let choosing = agent_execution::continuation::choosing_mode(host, chat, mode).unwrap();
        handle
            .command(chat::Command::SetPermissionMode { mode: mode.into() })
            .unwrap();
        drop(choosing);
    }

    /// Starts a turn in the chat of `handle` that goes on for a minute.
    #[cfg(target_os = "linux")]
    fn long_turn(handle: &Handle, root: &std::path::Path) {
        std::fs::write(root.join("home/.codex/fixture-turn-pause"), "60").unwrap();
        handle
            .command(chat::Command::Prompt {
                text: "Fix the test".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            })
            .unwrap();
        agent_execution::tests::eventually(
            || handle.turn_state().running,
            "the turn did not begin",
        );
    }

    /// What a turn under way still has is nobody's last choice, so it can't
    /// take the place of the narrower one Codex has for the next.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_wider_mode_chosen_again_during_a_turn_counts_only_once_codex_has_it() {
        if agent_execution::tests::isolated("host::chat::capacity::provider_retirement::tests::a_wider_mode_chosen_again_during_a_turn_counts_only_once_codex_has_it").is_some() {
            return;
        }
        let (host, request, path) = fixture();
        let host_lease = lease(&host);
        let broker = notifications(&host);
        let root = path.parent().unwrap();
        let (_, source, handle) = codex_agent(&host, request, root);
        at_rest(&host, source.id);
        choose_mode(&host, source.id, &handle, "yolo");
        agent_execution::tests::eventually(
            || handle.permission_mode().as_deref() == Some("yolo"),
            "Codex did not take full access",
        );
        long_turn(&handle, root);
        choose_mode(&host, source.id, &handle, "readOnly");
        agent_execution::tests::eventually(
            || handle.permission_modes() == (Some("yolo".into()), Some("readOnly".into())),
            "the narrower mode was not told as the next turn's",
        );

        // Codex is yet to be told of this one.
        let choosing =
            agent_execution::continuation::choosing_mode(&host, source.id, "yolo").unwrap();
        let next = agent_execution::owed_modes::OwedModes::default();
        next.load(&agent_execution::registry(&host).unwrap().lock().unwrap())
            .unwrap();
        assert_eq!(
            next.get(codex_thread()).as_deref(),
            Some("readOnly"),
            "the next process is given the one Codex took last"
        );
        assert!(
            !next.chose(codex_thread(), |mode| mode == "yolo"),
            "the narrower choice ended the one before"
        );
        drop(choosing);
        crate::host::finish_chat_shutdown(&host).unwrap();
        drop(broker);
        drop(host_lease);
    }

    /// Pausing a goal leaves Codex less to do, whichever mode the chat has.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_goal_can_be_paused_while_codex_does_not_answer_for_the_mode() {
        if agent_execution::tests::isolated("host::chat::capacity::provider_retirement::tests::a_goal_can_be_paused_while_codex_does_not_answer_for_the_mode").is_some() {
            return;
        }
        let (host, request, path) = fixture();
        let host_lease = lease(&host);
        let broker = notifications(&host);
        let root = path.parent().unwrap();
        let home = root.join("home/.codex");
        std::fs::write(home.join("fixture-goals"), "").unwrap();
        std::fs::write(
            home.join("fixture-permissions.json"),
            r#"{"approvalPolicy":"on-request","sandbox":{"type":"workspaceWrite"}}"#,
        )
        .unwrap();
        let (_, source, handle) = codex_agent(&host, request, root);
        at_rest(&host, source.id);
        assert_eq!(handle.permission_mode().as_deref(), Some("workspaceWrite"));
        std::fs::write(home.join("fixture-mode-updates"), "unanswered").unwrap();
        let session = host.lock().unwrap().chats[&source.id].current_session();
        // It has more than this. A chat goes on without one that allows more.
        agent_execution::continuation::opens(&host, &session, Some("readOnly"));
        assert_eq!(
            host.services().owed_modes().get(codex_thread()).as_deref(),
            Some("readOnly")
        );
        host.lock()
            .unwrap()
            .chats
            .get_mut(&source.id)
            .unwrap()
            .stream()
            .subscribers
            .insert(17, false);
        let says = |command: &str| {
            crate::host::chat::process(
                &host,
                17,
                ClientRequest::ChatCommand {
                    chat_id: source.id,
                    command: chat::Command::Slash {
                        command: command.into(),
                    },
                },
            )
        };
        let refused = says("/goal ship it").unwrap_err();
        assert!(refused.message.contains("permission mode"), "{refused:?}");
        let paused = says("/goal pause");
        // There is none, which Codex says itself.
        if let Err(error) = &paused {
            assert!(!error.message.contains("permission mode"), "{error:?}");
        }
        crate::host::finish_chat_shutdown(&host).unwrap();
        drop(broker);
        drop(host_lease);
    }

    /// Codex saves its queue, and its next server runs that as soon as the
    /// thread resumes, though the stopped chat still holds it for the person.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_crashed_codex_does_not_run_what_it_had_queued() {
        use crate::host::chat::CrashResume;

        if agent_execution::tests::isolated("host::chat::capacity::provider_retirement::tests::a_crashed_codex_does_not_run_what_it_had_queued").is_some() {
            return;
        }
        let (host, request, path) = fixture();
        let host_lease = lease(&host);
        let broker = notifications(&host);
        let root = path.parent().unwrap();
        let home = root.join("home/.codex");
        let queue = home.join("fixture-queue.json");
        std::fs::write(&queue, "[]").unwrap();
        let (agent, source, handle) = codex_agent(&host, request, root);
        let current = || host.lock().unwrap().chats[&source.id].current_session();
        queue_messages(&handle, root, &["Then update the docs"]);
        crash_codex(&host, &source, &handle, &CrashResume::Queued(1));

        // A message to the agent gives the queued one to nobody.
        let prompt = agent_execution::submit(
            &host,
            &Authority::default(),
            Submit {
                name: None,
                destination: Destination::Existing(agent),
                prompt: "Carry on".into(),
                idempotency_key: "carry on".into(),
            },
        )
        .unwrap();
        let refused = settled(&host, prompt.run.id);
        assert_eq!(refused.state, State::Failed, "{refused:?}");
        let way_on = format!(
            "Resuming keeps them for the chat's draft, unsent. Run `cagents resume {}`, then send the message again",
            source.id
        );
        assert!(format!("{refused:?}").contains(&way_on), "{refused:?}");
        assert!(
            std::fs::read_to_string(&queue)
                .unwrap()
                .contains("Then update the docs")
        );

        keep_receipts(&host, &root.join("receipts"));
        let ServerResponse::ChatAttached { snapshot, .. } = crate::host::chat::process(
            &host,
            17,
            ClientRequest::ChatResumeDirect {
                source: current(),
                execution_environment: Default::default(),
            },
        )
        .unwrap() else {
            panic!("the crashed Codex chat did not reopen");
        };
        assert!(!snapshot.exited);
        assert!(snapshot.queued_messages.is_empty());
        assert_eq!(std::fs::read_to_string(&queue).unwrap(), "[]");
        assert!(!home.join("fixture-queue-ran.json").exists());
        // The window may end before it has saved its draft.
        assert_eq!(kept_messages(&host, source.id), ["Then update the docs"]);
        // The daemon waits for chats that somebody still holds.
        drop(handle);
        crate::host::finish_chat_shutdown(&host).unwrap();
        drop(broker);
        drop(host_lease);
    }

    /// Gives the host somewhere to keep queued messages, or a new reader of
    /// what is there, as a daemon that has just started has.
    #[cfg(target_os = "linux")]
    fn keep_receipts(host: &SharedHost, runtime: &std::path::Path) {
        std::fs::create_dir_all(runtime).unwrap();
        let state = host.lock().unwrap();
        let boot = state.proof().boot_id.clone();
        state.exited_queue_archive.replace(Arc::new(
            crate::host::chat::queue_transfer::Archive::new(runtime, boot),
        ));
    }

    /// What the next window to show chat `id`, which runs, is told was kept.
    #[cfg(target_os = "linux")]
    fn kept_messages(host: &SharedHost, id: TerminalId) -> Vec<String> {
        let (current, resident) = {
            let state = host.lock().unwrap();
            let record = &state.chats[&id];
            assert!(!record.handle().is_completed());
            (record.current_session(), record.execution_instance())
        };
        let ended = host
            .exited_queue_archive()
            .prior_execution(&current, &current, resident)
            .expect("nothing says that messages were kept");
        let ServerResponse::ChatExitedQueue {
            queued: Some(page), ..
        } = crate::host::chat::process(
            host,
            17,
            ClientRequest::ChatReadExitedQueue {
                source: current,
                execution: Some(ended),
            },
        )
        .unwrap()
        else {
            panic!("the queued messages were not kept");
        };
        let kept: chat::ExitedQueue = postcard::from_bytes(&page.bytes).unwrap();
        kept.messages
            .into_iter()
            .map(|message| message.text)
            .collect()
    }

    /// `cagents resume` shows nobody the queued messages, so they are saved for
    /// the next window that does before Codex loses them.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_agent_resumes_a_crashed_codex_and_its_queued_messages_go_to_the_draft() {
        use crate::agent_execution::{Operation, Reply};
        use crate::host::chat::CrashResume;

        if agent_execution::tests::isolated("host::chat::capacity::provider_retirement::tests::an_agent_resumes_a_crashed_codex_and_its_queued_messages_go_to_the_draft").is_some() {
            return;
        }
        let (host, request, path) = fixture();
        let host_lease = lease(&host);
        let broker = notifications(&host);
        let root = path.parent().unwrap();
        let home = root.join("home/.codex");
        let queue = home.join("fixture-queue.json");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(&queue, "[]").unwrap();
        // What an agent that asks for approval gives its Codex agents.
        std::fs::write(
            home.join("fixture-permissions.json"),
            r#"{"approvalPolicy":"untrusted","sandbox":{"type":"workspaceWrite","writableRoots":[],
                "networkAccess":false,"excludeTmpdirEnvVar":false,"excludeSlashTmp":false}}"#,
        )
        .unwrap();
        let mut starts = request.clone();
        starts.idempotency_key = "its owner".into();
        let Destination::New(spec) = &mut starts.destination else {
            unreachable!();
        };
        spec.permission_mode = Some("default".into());
        let owner = agent_execution::submit(&host, &Authority::default(), starts).unwrap();
        assert_eq!(settled(&host, owner.run.id).state, State::Succeeded);
        let owner = agent_execution::tests::agent_authority(&host, owner.agent.id);
        let (_, source, handle) = codex_agent_of(&host, &owner, request, root);
        let texts = ["Then update the docs", "Then open a pull request"];
        queue_messages(&handle, root, &texts);
        crash_codex(&host, &source, &handle, &CrashResume::Queued(2));
        let kept = std::fs::read_to_string(&queue).unwrap();
        let resume = || {
            let operation = Operation::Resume(source.id.to_string());
            match agent_execution::process(&host, owner.clone(), operation) {
                Ok(Reply::Resumed(resumed)) => Ok(resumed),
                Ok(reply) => panic!("{reply:?}"),
                Err(refused) => Err(refused),
            }
        };

        // This daemon has nowhere to save them yet.
        let unsaved = resume().unwrap_err();
        assert!(unsaved.contains("they stay queued"), "{unsaved}");
        assert_eq!(std::fs::read_to_string(&queue).unwrap(), kept);
        assert_eq!(
            std::fs::read_to_string(home.join("fixture-resume-audit")).unwrap(),
            ""
        );

        // A window still open on the stopped provider loses its old
        // subscription. It must learn this without sending a command.
        let reader = 23;
        let read = |request| crate::host::chat::process(&host, reader, request);
        read(ClientRequest::ChatAttach {
            session: source.clone(),
        })
        .unwrap();
        let updates = {
            let mut state = host.lock().unwrap();
            state.chats[&source.id]
                .stream()
                .set_visibility(reader, true)
                .unwrap();
            state.register_client(reader)
        };
        let runtime = root.join("receipts");
        keep_receipts(&host, &runtime);
        let resumed = resume().unwrap();
        updates.close_after_drain();
        assert!(std::iter::from_fn(|| updates.pop()).any(|frame| matches!(
            frame.into_message(),
            ServerMessage::ChatChanged { chat_id } if chat_id == source.id
        )));
        let denied = read(ClientRequest::ChatRead {
            chat_id: source.id,
            after_generation: None,
        })
        .unwrap_err();
        assert_eq!(
            denied.code,
            crate::terminal_ipc::ProtocolErrorCode::PermissionDenied
        );
        assert_eq!(denied.message, chat::failure::NOT_ATTACHED);
        assert!(!resumed.already_running);
        assert_eq!(
            resumed.note.as_deref(),
            Some("The 2 messages still queued are kept for the chat's draft, unsent.")
        );
        assert_eq!(std::fs::read_to_string(&queue).unwrap(), "[]");
        assert!(!home.join("fixture-queue-ran.json").exists());

        // The next window to show the chat hears of them, also from a daemon
        // that has started since.
        for _ in 0..2 {
            assert_eq!(kept_messages(&host, source.id), texts);
            keep_receipts(&host, &runtime);
        }

        // No window has shown it when it crashes again with others queued.
        drop(handle);
        let handle = host.lock().unwrap().chats[&source.id].handle();
        let later = ["Then update the changelog"];
        queue_messages(&handle, root, &later);
        crash_codex(&host, &source, &handle, &CrashResume::Queued(1));
        let resumed = resume().unwrap();
        assert_eq!(
            resumed.note.as_deref(),
            Some("The message still queued is kept for the chat's draft, unsent.")
        );
        assert_eq!(std::fs::read_to_string(&queue).unwrap(), "[]");
        assert!(!home.join("fixture-queue-ran.json").exists());
        let all = [texts[0], texts[1], later[0]];
        assert_eq!(kept_messages(&host, source.id), all);
        assert_eq!(
            std::fs::read_dir(runtime.join("chat-exited-queues-v1"))
                .unwrap()
                .count(),
            1
        );
        // The daemon waits for chats that somebody still holds.
        drop(handle);
        crate::host::finish_chat_shutdown(&host).unwrap();
        drop(broker);
        drop(host_lease);
    }

    /// The daemon that follows the one that ran `source`, on the same store
    /// and boot, with `client` connected. The one before must be gone.
    #[cfg(target_os = "linux")]
    fn replacement_daemon(
        path: &std::path::Path,
        source: &chat::Session,
        client: ClientId,
    ) -> SharedHost {
        use crate::{
            host::state::{HostLock, HostState},
            model::{HostIncarnation, HostSessionId},
        };

        let mut state = HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("replacement-fixture"),
            host_incarnation: HostIncarnation::new("replacement-fixture"),
            boot_id: source.proof.as_ref().unwrap().boot_id.clone(),
        });
        state.install_model(crate::host::model::Registry::at(path).unwrap());
        state.register_client(client);
        Arc::new(HostLock::new(state))
    }

    /// What a window asks of the daemon for a saved chat: as it opens, and
    /// once the person writes in one that has stopped.
    #[cfg(target_os = "linux")]
    struct SavedWindow<'a> {
        host: &'a SharedHost,
        source: &'a chat::Session,
        home: &'a std::path::Path,
        /// The pane of a chat without an agent.
        pane: Option<crate::terminal_ipc::PaneResumeOrigin>,
    }

    #[cfg(target_os = "linux")]
    impl SavedWindow<'_> {
        const CLIENT: ClientId = 17;

        fn prepare(&self) -> Result<chat::Session, ProtocolError> {
            let source = self.source.clone();
            let request = match self.pane.clone() {
                Some(origin) => ClientRequest::ChatPreparePaneResume {
                    origin: Box::new(origin),
                    source,
                    with_queue: false,
                },
                None => ClientRequest::ChatPrepareResume { source },
            };
            crate::host::chat::process(self.host, Self::CLIENT, request).map(|response| {
                let ServerResponse::ChatResumePrepared { session } = response else {
                    panic!("Codex did not prepare its stopped conversation");
                };
                session
            })
        }

        fn started(&self) -> String {
            std::fs::read_to_string(self.home.join("fixture-resume-audit")).unwrap()
        }

        /// Neither opening the chat nor writing in it starts another Codex,
        /// and nothing says that this one stopped.
        fn assert_may_still_run(&self) {
            use crate::host::chat::upgrade_resolution::{resolve, resolve_existing};

            for refused in [
                resolve_existing(self.host, Self::CLIENT, self.source).map(drop),
                resolve(self.host, Self::CLIENT, self.source).map(drop),
            ] {
                let refused = refused.unwrap_err();
                assert_ne!(refused.code, ProtocolErrorCode::TerminalNotFound);
                assert!(refused.retryable, "{refused:?}");
            }
            // A chat whose helper is there is to be joined, not replaced.
            match self.prepare() {
                Ok(same) => assert_eq!(&same, self.source),
                Err(refused) => assert!(refused.retryable, "{refused:?}"),
            }
            assert_eq!(self.started(), "");
            assert!(
                !self
                    .host
                    .lock()
                    .unwrap()
                    .chats
                    .contains_key(&self.source.id)
            );
        }

        /// The chat opens as one that stopped, which starts nothing, and what
        /// the person writes then starts one Codex on the same conversation.
        fn assert_continues_when_asked(&self) -> Handle {
            use crate::host::chat::upgrade_resolution::{resolve, resolve_existing};

            for opened in [
                resolve_existing(self.host, Self::CLIENT, self.source),
                resolve(self.host, Self::CLIENT, self.source),
            ] {
                let stopped = opened.unwrap_err();
                assert_eq!(
                    stopped.code,
                    ProtocolErrorCode::TerminalNotFound,
                    "{stopped:?}"
                );
                assert!(stopped.retryable);
            }
            assert_eq!(self.started(), "");
            let reopened = self.prepare().unwrap();
            assert_eq!(reopened.id, self.source.id);
            assert_ne!(reopened.proof, self.source.proof);
            assert_eq!(
                self.prepare().unwrap(),
                reopened,
                "asking again starts another Codex"
            );
            assert_eq!(self.started(), format!("{}\n", codex_thread()));
            let handle = self.host.lock().unwrap().chats[&reopened.id].handle();
            assert_eq!(
                handle.confirmed_session_id().as_deref(),
                Some(codex_thread())
            );
            handle
        }
    }

    /// Its helper goes with it and leaves no record, so only the processes
    /// there are can show the next daemon that it ended (#12246).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_codex_chat_that_ended_before_its_daemon_was_replaced_continues_when_asked() {
        use crate::{
            daemon::holder_registry::{self as registry, Kind},
            host::chat::{CrashResume, lost_codex_owner_close_tests::CodexProcess},
        };

        if agent_execution::tests::isolated_with_own_programs("host::chat::capacity::provider_retirement::tests::a_codex_chat_that_ended_before_its_daemon_was_replaced_continues_when_asked").is_some() {
            return;
        }
        let (host, request, path) = fixture();
        let host_lease = lease(&host);
        let broker = notifications(&host);
        let root = path.parent().unwrap();
        let (_, source, handle) = codex_agent(&host, request, root);
        assert!(source.native_continuity.retains_provider());
        let mode = handle.permission_mode();
        crash_codex(&host, &source, &handle, &CrashResume::Ready);
        drop((handle, broker, host_lease, host));
        let control = registry::socket(&registry::directory(Kind::Native).unwrap(), source.id);
        assert_eq!(registry::execution_record(&control).unwrap(), None);

        let host = replacement_daemon(&path, &source, SavedWindow::CLIENT);
        let host_lease = lease(&host);
        let broker = notifications(&host);
        let window = SavedWindow {
            host: &host,
            source: &source,
            home: &root.join("home/.codex"),
            pane: None,
        };
        // Somebody has the conversation open in a terminal.
        let elsewhere = CodexProcess::new(root, &["resume", codex_thread()]);
        window.assert_may_still_run();
        drop(elsewhere);
        // Codex was installed again since, in a folder of its new version.
        let moved = move_codex(root);
        let successor = window.assert_continues_when_asked();
        let environment = successor.execution_environment();
        assert_eq!(
            crate::account::probe::find_executable(
                "codex",
                environment.0.get("PATH").map(std::ffi::OsStr::new)
            ),
            Some(moved)
        );
        assert_eq!(successor.permission_mode(), mode);
        crate::host::finish_chat_shutdown(&host).unwrap();
        drop((broker, host_lease));
    }

    /// A helper that can't be reached may still run its Codex. Once both are
    /// gone the chat continues, without the work they were at.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_codex_chat_whose_helper_cannot_be_reached_waits_until_that_has_ended() {
        use crate::daemon::holder_registry::{self as registry, Kind, Process};

        if agent_execution::tests::isolated_with_own_programs("host::chat::capacity::provider_retirement::tests::a_codex_chat_whose_helper_cannot_be_reached_waits_until_that_has_ended").is_some() {
            return;
        }
        let (host, request, path) = fixture();
        let host_lease = lease(&host);
        let broker = notifications(&host);
        let root = path.parent().unwrap();
        let home = root.join("home/.codex");
        let (agent, source, handle) = codex_agent(&host, request, root);
        std::fs::write(home.join("fixture-turn-pause"), "60").unwrap();
        let turns = home.join("fixture-turn-audit.json");
        std::fs::write(&turns, "[]").unwrap();
        let turns = || {
            let turns = std::fs::read_to_string(&turns).unwrap();
            serde_json::from_str::<Vec<serde_json::Value>>(&turns).unwrap()
        };
        let (cut_off, _) = agent_execution::prompt(
            &host,
            &Authority::default(),
            Submit {
                name: None,
                destination: Destination::Existing(agent),
                prompt: "Fix the test".into(),
                idempotency_key: "cut-off".into(),
            },
            false,
        )
        .unwrap();
        agent_execution::tests::eventually(
            || turns().len() == 1 && handle.finished_at().is_none(),
            "the second turn never began",
        );
        handle.preserve_for_restart().unwrap();
        drop((handle, broker, host_lease, host));

        let control = registry::socket(&registry::directory(Kind::Native).unwrap(), source.id);
        let owner = registry::execution_record(&control).unwrap().unwrap();
        std::fs::remove_file(&control).unwrap();
        let host = replacement_daemon(&path, &source, SavedWindow::CLIENT);
        let host_lease = lease(&host);
        let broker = notifications(&host);
        let window = SavedWindow {
            host: &host,
            source: &source,
            home: &home,
            pane: None,
        };
        let gone = |process: &Process| {
            // This test started them, so they wait for it to notice.
            unsafe { libc::waitpid(process.pid, std::ptr::null_mut(), libc::WNOHANG) };
            Process::read(process.pid).is_err()
        };
        assert!(owner.holder.is_current() && owner.root.is_current());
        window.assert_may_still_run();
        // Codex has ended, but not the helper that could start more of it.
        unsafe {
            libc::kill(owner.holder.pid, libc::SIGSTOP);
            libc::kill(-owner.root.pid, libc::SIGKILL);
        }
        window.assert_may_still_run();
        unsafe { libc::kill(owner.holder.pid, libc::SIGKILL) };
        agent_execution::tests::eventually(
            || gone(&owner.holder) && gone(&owner.root),
            "the helper and its Codex did not end",
        );

        cut_off_last_turn(&home);
        let successor = window.assert_continues_when_asked();
        assert_says_interrupted(&successor);
        let run = settled(&host, cut_off.run.id);
        assert_eq!(run.state, State::Cancelled, "{run:?}");
        assert_eq!(turns().len(), 1, "the unfinished work was sent again");
        crate::host::finish_chat_shutdown(&host).unwrap();
        drop((broker, host_lease));
    }

    /// Moves Codex to a folder that only the shell knows of, as a version
    /// manager does with an update. The test runs with its own programs only.
    #[cfg(target_os = "linux")]
    fn move_codex(root: &std::path::Path) -> std::path::PathBuf {
        use crate::account::probe::find_executable;

        let moved = root.join("next-version/codex");
        std::fs::create_dir(moved.parent().unwrap()).unwrap();
        std::fs::rename(root.join("bin/codex"), &moved).unwrap();
        agent_execution::tests::set_shell_path(root, &["bin", "tools", "next-version"]);
        let own = std::env::var_os("PATH").unwrap();
        let shell = crate::host::chat::daemon_shell_search_path(None, true).unwrap();
        for folder in std::env::split_paths(&own).chain(std::env::split_paths(&shell)) {
            assert!(
                folder.starts_with(root),
                "a Codex outside the fixture could start: {folder:?}"
            );
        }
        assert_eq!(find_executable("codex", Some(own.as_os_str())), None);
        assert_eq!(
            find_executable("codex", Some(shell.as_os_str())),
            Some(moved.clone())
        );
        moved
    }

    /// The fixture saves only the turns it finished. Codex also has the one it
    /// was cut off in.
    #[cfg(target_os = "linux")]
    fn cut_off_last_turn(home: &std::path::Path) {
        let rollouts = crate::account::handoff::codex_histories(home, codex_thread()).unwrap();
        let saved = rollouts[0].with_file_name(format!("turn-{}.json", codex_thread()));
        let mut state: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&saved).unwrap()).unwrap();
        state["latest"]["status"] = "inProgress".into();
        std::fs::write(&saved, state.to_string()).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn assert_says_interrupted(handle: &Handle) {
        agent_execution::tests::eventually(
            || {
                handle
                    .snapshot(None)
                    .is_some_and(|snapshot| snapshot.detail == chat::TURN_INTERRUPTED)
            },
            "the chat doesn't say that its last turn was cut off",
        );
    }

    /// A chat somebody started in a pane has no agent, and so no run that
    /// could say that its work was cut off. It has the settings it was started
    /// with, whatever the daemon's own are.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_codex_chat_without_an_agent_that_was_killed_continues_from_its_pane() {
        use crate::{
            host::chat::CrashResume,
            model::{CardId, CardKind},
            terminal_ipc::{PaneChatStart, PaneResumeOrigin},
            workspace_model::{
                ModelEdit,
                views::{Change, Pane, Scope},
            },
        };
        const GATEWAY: (&str, &str) = ("OPENAI_BASE_URL", "https://example.invalid");

        if agent_execution::tests::isolated_with_own_programs("host::chat::capacity::provider_retirement::tests::a_codex_chat_without_an_agent_that_was_killed_continues_from_its_pane").is_some() {
            return;
        }
        let (host, request, path) = fixture();
        let host_lease = lease(&host);
        let broker = notifications(&host);
        let root = path.parent().unwrap();
        let home = root.join("home/.codex");
        install_idle_codex(root);
        let turns = home.join("fixture-turn-audit.json");
        std::fs::write(&turns, "[]").unwrap();
        let turns = || {
            let turns = std::fs::read_to_string(&turns).unwrap();
            serde_json::from_str::<Vec<serde_json::Value>>(&turns)
                .unwrap()
                .len()
        };
        host.lock().unwrap().register_client(SavedWindow::CLIENT);
        let Destination::New(spec) = request.destination else {
            unreachable!();
        };
        let mut draft = chat::fresh_session(
            Provider::Codex,
            TerminalId::new(),
            spec.target.directory.clone(),
            &crate::account::Account::system(Provider::Codex),
        )
        .unwrap();
        let (name, value) = GATEWAY;
        assert!(std::env::var_os(name).is_none());
        let settings = &mut draft.launch.recipe.environment;
        settings.insert(name.into(), value.into());
        let card = CardId::new();
        let scope = Scope::Worktree {
            repository: spec.target.repository,
            path: spec.target.directory,
        };
        let registry = agent_execution::registry(&host).unwrap();
        let identity = {
            let mut store = registry.lock().unwrap();
            store
                .apply(&ModelEdit::SeedView {
                    scope: scope.clone(),
                    panes: vec![Pane {
                        id: card,
                        title: "Codex".into(),
                        user_title: None,
                        agent_title: None,
                        pending_terminal_start: false,
                        width_fraction: 0.5,
                        kind: CardKind::Chat(draft.clone()),
                        scope: None,
                    }],
                    closed: vec![],
                })
                .unwrap();
            store.model().unwrap().identity
        };
        let started = crate::host::chat::process(
            &host,
            SavedWindow::CLIENT,
            ClientRequest::ChatStartInPane {
                pane: PaneChatStart {
                    registry: identity,
                    card,
                    source: draft.clone(),
                    allow_local: false,
                },
                session: chat::Session {
                    id: TerminalId::new(),
                    ..draft
                },
                execution_environment: Default::default(),
            },
        );
        let ServerResponse::ChatAttached { session, .. } = started.unwrap() else {
            panic!("the pane did not start its chat");
        };
        let handle = host.lock().unwrap().chats[&session.id].handle();
        agent_execution::tests::eventually(|| handle.is_ready(), "Codex did not become ready");
        handle
            .command(chat::Command::Prompt {
                text: "Read the test".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            })
            .unwrap();
        let current = || host.lock().unwrap().chats[&session.id].current_session();
        agent_execution::tests::eventually(
            || handle.finished_at().is_some() && current().native_continuity.retains_provider(),
            "the first turn did not finish",
        );
        long_turn(&handle, root);
        assert_eq!(turns(), 2);
        let source = current();
        // The window saves what it is attached to.
        let view = registry
            .lock()
            .unwrap()
            .view_snapshot(&scope)
            .unwrap()
            .0
            .unwrap();
        let before = view.panes[0].clone();
        let mut pane = before.clone();
        pane.kind = CardKind::Chat(source.clone());
        crate::host::workspace::edit(
            &host,
            SavedWindow::CLIENT,
            ModelEdit::ChangeView {
                scope,
                expected_revision: view.revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Update { before, pane },
            },
        )
        .unwrap();
        assert!(
            registry
                .lock()
                .unwrap()
                .agent_for_session(source.id)
                .unwrap()
                .is_none()
        );
        crash_codex(&host, &source, &handle, &CrashResume::Ready);
        drop((handle, registry, broker, host_lease, host));
        cut_off_last_turn(&home);

        let host = replacement_daemon(&path, &source, SavedWindow::CLIENT);
        let host_lease = lease(&host);
        let broker = notifications(&host);
        let window = SavedWindow {
            host: &host,
            source: &source,
            home: &home,
            pane: Some(PaneResumeOrigin {
                registry: identity,
                card,
                source: source.clone(),
            }),
        };
        let successor = window.assert_continues_when_asked();
        assert_says_interrupted(&successor);
        assert_eq!(turns(), 2, "the unfinished work was sent again");
        let settings = successor.recovery_environment();
        assert_eq!(settings.get(name).map(String::as_str), Some(value));
        crate::host::finish_chat_shutdown(&host).unwrap();
        drop((broker, host_lease));
    }

    /// Parks a Codex chat and opens it again, on another daemon with
    /// `replace_daemon`.
    #[cfg(target_os = "linux")]
    fn parked_codex_account(test_name: &str, replace_daemon: bool, meanwhile: Meanwhile) {
        use std::io::Write as _;

        let network = meanwhile == Meanwhile::ProjectWithNetworkOff;
        let turn_off = network || meanwhile == Meanwhile::ProjectOff;
        let exact = format!("host::chat::capacity::provider_retirement::tests::{test_name}");
        if agent_execution::tests::isolated_with_own_programs(&exact).is_some() {
            return;
        }
        let (mut host, request, path) = fixture();
        let mut host_lease = lease(&host);
        let mut broker = notifications(&host);
        let root = path.parent().unwrap();
        let home = root.join("home/.codex");
        let alternate = root.join("home/alternate-codex");
        std::fs::create_dir(&alternate).unwrap();
        std::fs::write(alternate.join("fixture-idle-goal.json"), "null").unwrap();
        let project = root.join("project");
        if turn_off {
            std::fs::create_dir(project.join(".codex")).unwrap();
            std::fs::write(
                project.join(".codex/config.toml"),
                if network {
                    "[sandbox_workspace_write]\nnetwork_access = true\n"
                } else {
                    "sandbox_mode = \"workspace-write\"\n"
                },
            )
            .unwrap();
            if network {
                let own = "sandbox_mode = \"workspace-write\"\n";
                std::fs::write(home.join("config.toml"), own).unwrap();
            }
            std::fs::write(
                home.join("fixture-permissions.json"),
                serde_json::json!({
                    "approvalPolicy": "on-request",
                    "sandbox": {"type": "workspaceWrite", "networkAccess": network},
                })
                .to_string(),
            )
            .unwrap();
        }
        let (agent, source, handle) = codex_agent(&host, request, root);
        let thread = codex_thread();

        agent_execution::tests::eventually(
            || {
                // Send the eligibility check first, then give the idle goal
                // response a chance to arrive between simulated timer sweeps.
                Sweep::default().collect(&host, u64::MAX);
                handle.provider_parked()
            },
            "Codex did not park after confirming its goal was absent",
        );
        if turn_off {
            assert_eq!(handle.permission_mode().as_deref(), Some("workspaceWrite"));
            // Codex records what a turn ran with.
            let turn = serde_json::json!({
                "timestamp": "2020-01-01T00:00:00.000Z", "type": "turn_context", "payload": {
                    "approval_policy": "on-request",
                    "sandbox_policy": {"type": "workspace-write", "network_access": network},
                },
            });
            let rollouts = crate::account::handoff::codex_histories(&home, thread).unwrap();
            let [rollout] = &rollouts[..] else {
                panic!("Codex did not save its thread once");
            };
            let mut rollout = std::fs::File::options().append(true).open(rollout).unwrap();
            writeln!(rollout, "{turn}").unwrap();
            let mut settings = crate::settings::AppSettings::default();
            let project = project.canonicalize().unwrap();
            settings
                .project_trust
                .insert(project.to_str().unwrap().to_owned(), false);
            let path = crate::instance::settings_path().unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            crate::settings::save(&path, &settings).unwrap();
        }
        let client = 17;
        let ServerResponse::ChatAttached { session, snapshot } = crate::host::chat::process(
            &host,
            client,
            ClientRequest::ChatAttach {
                session: source.clone(),
            },
        )
        .unwrap() else {
            panic!("The saved pane did not attach to its paused conversation");
        };
        assert_eq!(session, source);
        assert!(snapshot.provider_parked);
        handle.preserve_for_restart().unwrap();
        {
            let state = host.lock().unwrap();
            assert!(state.provider_ended(source.id, &state.chats[&source.id]));
        }
        if meanwhile == Meanwhile::OpensLooser {
            std::fs::write(
                home.join("fixture-permissions.json"),
                serde_json::json!({
                    "approvalPolicy": "on-request",
                    "sandbox": {"type": "dangerFullAccess"},
                    "ignoresResume": true,
                })
                .to_string(),
            )
            .unwrap();
            let refused = crate::host::chat::process(
                &host,
                client,
                ClientRequest::ChatResumeDirect {
                    source: source.clone(),
                    execution_environment: Default::default(),
                },
            )
            .unwrap_err();
            assert_eq!(
                refused.message,
                chat::protocol::codex::OPENS_DIFFERENTLY,
                "{refused:?}"
            );
            // What it says to do.
            agent_execution::process(
                &host,
                Authority::default(),
                crate::agent_execution::Operation::Close(agent),
            )
            .unwrap();
            let mut again = source.clone();
            // As the Resume list offers it: its old server's address goes.
            again.reset_owned_codex_listener();
            again.id = TerminalId::new();
            again.proof = None;
            again.native_continuity = Default::default();
            again.launch.session_id = Some(thread.into());
            let ServerResponse::ChatAttached { session, .. } = crate::host::chat::process(
                &host,
                client,
                ClientRequest::ChatStart {
                    session: again,
                    source: None,
                    terminate_source: false,
                    execution_environment: Default::default(),
                },
            )
            .unwrap() else {
                panic!("the closed conversation did not open from Resume");
            };
            let reopened = host.lock().unwrap().chats[&session.id].handle();
            agent_execution::tests::eventually(
                || {
                    reopened.confirmed_session_id().as_deref() == Some(thread)
                        && reopened.permission_mode().as_deref() == Some("readOnly")
                },
                "the closed conversation did not open in the mode it had",
            );
            crate::host::finish_chat_shutdown(&host).unwrap();
            drop(broker);
            drop(host_lease);
            return;
        }
        if replace_daemon {
            assert!(source.native_continuity.retains_provider());
            drop(broker);
            drop(host_lease);
            drop(host);
            host = replacement_daemon(&path, &source, client);
            host_lease = lease(&host);
            broker = notifications(&host);

            let stopped =
                crate::host::chat::upgrade_resolution::resolve_existing(&host, client, &source)
                    .unwrap_err();
            assert_eq!(
                stopped.code,
                ProtocolErrorCode::TerminalNotFound,
                "{stopped:?}"
            );
            assert!(!host.lock().unwrap().chats.contains_key(&source.id));
            assert_eq!(
                std::fs::read_to_string(home.join("fixture-resume-audit")).unwrap(),
                ""
            );
        }
        let session = if replace_daemon {
            use crate::{
                host::chat::codex_reconnect::CONFIRMING,
                upgrade::handoff::CODEX_RECONNECT_CONFIRMATION,
            };
            move_codex(root);
            let prepare = || -> chat::Session {
                let ServerResponse::ChatResumePrepared { session } = crate::host::chat::process(
                    &host,
                    client,
                    ClientRequest::ChatPrepareResume {
                        source: source.clone(),
                    },
                )
                .unwrap() else {
                    panic!("Codex did not prepare its parked conversation");
                };
                session
            };
            // A long conversation: Codex is asked for the thread, and has not
            // answered after the whole wait an update allows it.
            let hold = home.join("fixture-hold-thread-resume");
            std::fs::write(&hold, "").unwrap();
            CONFIRMING.set(Some(Box::new(move |patience: Duration| {
                assert_eq!(patience, crate::host::chat::OPENING_SAVED);
                agent_execution::tests::eventually(
                    || std::fs::read_to_string(&hold).unwrap() == format!("{thread}\n"),
                    "Codex was not asked for its original thread",
                );
                std::fs::remove_file(&hold).unwrap();
                patience.saturating_sub(CODEX_RECONNECT_CONFIRMATION)
            })));
            let reopened = prepare();
            assert!(
                CONFIRMING.take().is_none(),
                "the reopening never waited for Codex"
            );
            assert_ne!(reopened.proof, source.proof);
            assert_eq!(
                prepare(),
                reopened,
                "retry an already processed explicit prepare"
            );
            let ServerResponse::ChatAttached { session, .. } = crate::host::chat::process(
                &host,
                client,
                ClientRequest::ChatAttach {
                    session: reopened.clone(),
                },
            )
            .unwrap() else {
                panic!("Codex did not attach its original conversation");
            };
            assert_eq!(session, reopened);
            session
        } else {
            let execution_environment =
                crate::terminal_ipc::ChatExecutionEnvironment(BTreeMap::from([
                    ("CODEX_HOME".into(), alternate.to_str().unwrap().into()),
                    ("OPENAI_BASE_URL".into(), "https://example.invalid".into()),
                ]));
            let ServerResponse::ChatAttached { session, .. } = crate::host::chat::process(
                &host,
                client,
                ClientRequest::ChatResumeDirect {
                    source: source.clone(),
                    execution_environment,
                },
            )
            .unwrap() else {
                panic!("Codex did not reopen its parked conversation");
            };
            session
        };
        assert_eq!(session.id, source.id);
        let successor = host.lock().unwrap().chats[&session.id].handle();
        agent_execution::tests::eventually(
            || successor.confirmed_session_id().as_deref() == Some(thread),
            "Codex did not confirm its original thread",
        );
        if network {
            assert_eq!(
                successor.permission_mode().as_deref(),
                Some("workspaceWrite")
            );
            let policies = [&handle, &successor].map(|chat| chat.codex_idle_policy().unwrap());
            let [had, has] = policies;
            assert!(had.is_kept_by(&has) && !has.is_kept_by(&had));
        } else if turn_off {
            assert_eq!(successor.permission_mode().as_deref(), Some("readOnly"));
            let says = |item: &chat::Item| {
                matches!(&item.content, chat::ItemContent::Delivery { body, .. }
                    if body.contains("doesn’t start in it"))
            };
            agent_execution::tests::eventually(
                || {
                    successor
                        .snapshot(None)
                        .is_some_and(|snapshot| snapshot.items.iter().any(|item| says(item)))
                },
                "the chat doesn't say which mode it is held to",
            );
        }
        assert_eq!(
            successor.launch_account_scope().unwrap().canonical_home,
            home.canonicalize().unwrap()
        );
        assert_eq!(
            successor.recovery_environment().get("OPENAI_BASE_URL"),
            handle.recovery_environment().get("OPENAI_BASE_URL")
        );
        assert_eq!(
            std::fs::read_to_string(home.join("fixture-resume-audit")).unwrap(),
            format!("{thread}\n")
        );
        assert!(!alternate.join("fixture-idle-server-pid").exists());
        crate::host::finish_chat_shutdown(&host).unwrap();
        drop(broker);
        drop(host_lease);
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn a_resumed_provider_can_retire_without_receiving_a_turn() {
        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let authority = Authority::default();
        let accepted = agent_execution::submit(&host, &authority, request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, conversation) = confirmed_conversation(&host, &path, &accepted);

        // An update handed this conversation over while it sat idle.
        let current = host.lock().unwrap().chats[&source.id].current_session();
        let handed = agent_execution::tests::HandedOver::record(&host, &current);

        // A stop that left the conversation running withdraws its record:
        // whatever loses it later is a loss.
        let attempt = DeliberateClose::record(&host, source.id, CloseReason::IdleProvider).unwrap();
        assert!(handed.closed_on_purpose());
        drop(attempt);
        assert!(
            !handed.closed_on_purpose(),
            "a conversation still listed is not accounted as closed"
        );

        // An unconfirmed remote stop keeps its record until the proxy reports
        // either a newer running state (withdrawing it) or closure (keeping it) (#8051).
        let unconfirmed =
            DeliberateClose::record(&host, source.id, CloseReason::IdleProvider).unwrap();
        let running_handle = host.lock().unwrap().chats[&source.id].handle();
        let recorded_gen = running_handle.observe_next_update();
        unconfirmed.defer_until_settled();
        assert!(
            handed.closed_on_purpose(),
            "unconfirmed stop keeps its deliberate-close record while unsettled"
        );
        crate::host::chat::changed(
            &Arc::downgrade(&host),
            source.id,
            crate::chat::runtime::Update::Observed {
                generation: recorded_gen + 1,
            },
        );
        assert!(
            !handed.closed_on_purpose(),
            "a newer running observation withdraws the unconfirmed deliberate-close record"
        );

        let mut sweep = Sweep::default();
        let now = agent_execution::now() + UNKNOWN_CACHE_IDLE.as_millis() as u64;
        sweep.collect(&host, now);
        assert!(
            host.lock().unwrap().chats[&source.id]
                .handle()
                .provider_parked()
        );
        assert!(
            !crate::host::chat::chat_list_inventory(&host.lock().unwrap())
                .iter()
                .any(|listed| listed.id == source.id),
            "a parked provider's conversation is no longer listed"
        );
        assert!(
            handed.closed_on_purpose(),
            "the update accounts for the conversation whose idle provider stopped"
        );

        let client = agent_execution::EXECUTION_CLIENT;
        let ServerResponse::ChatResumePrepared { session } =
            crate::host::chat::process(&host, client, ClientRequest::ChatPrepareResume { source })
                .unwrap()
        else {
            panic!("the original conversation did not prepare a resume");
        };
        let ServerResponse::ChatAttached { session, .. } = crate::host::chat::process(
            &host,
            client,
            ClientRequest::ChatStart {
                session,
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        )
        .unwrap() else {
            panic!("the original conversation did not reopen");
        };
        let handle = host.lock().unwrap().chats[&session.id].handle();
        assert!(
            !handed.closed_on_purpose(),
            "reopening a parked conversation withdraws its earlier deliberate-close record (#8051)"
        );
        assert_eq!(
            handle.confirmed_session_id().as_deref(),
            Some(conversation.as_str())
        );
        assert_eq!(handle.finished_at(), None);
        let expiry = deadline(now, None);
        sweep.collect(&host, now);
        sweep.collect(&host, expiry - 1);
        assert!(handle.provider_process().unwrap().is_current());
        sweep.collect(&host, expiry);
        assert!(handle.provider_parked());
        assert!(
            agent_execution::standings(&host)
                .contains(&(session.id, crate::agent::standing::Standing::Idle)),
            "a conversation left alone since it was reopened is still starting"
        );

        let (next, _) = agent_execution::prompt(
            &host,
            &authority,
            Submit {
                name: None,
                destination: Destination::Existing(accepted.agent.id),
                prompt: "Continue after the idle restore".into(),
                idempotency_key: "after-idle-restore".into(),
            },
            false,
        )
        .unwrap();
        assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
        assert_eq!(confirmed_conversation(&host, &path, &next).1, conversation);

        let root = path.parent().unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("spawns"))
                .unwrap()
                .lines()
                .count(),
            3
        );
        assert_eq!(
            std::fs::read_to_string(root.join("prompts"))
                .unwrap()
                .lines()
                .count(),
            2
        );
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    /// Text and items are not announced to the daemon, which then holds an
    /// older generation than the provider's helper.
    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn output_after_the_turn_does_not_put_off_a_retirement() {
        if isolated_retained() {
            return;
        }
        let (host, mut request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        request.prompt = "TRAILING_OUTPUT".into();
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, _) = confirmed_conversation(&host, &path, &accepted);
        let handle = host.lock().unwrap().chats[&source.id].handle();
        std::fs::write(path.parent().unwrap().join("trailing-output"), "").unwrap();
        agent_execution::tests::eventually(
            || {
                handle.snapshot(None).is_some_and(|snapshot| {
                    snapshot.generation > handle.resident_generation()
                        && snapshot.items.iter().any(|item| item.id == "trailing-4")
                })
            },
            "the output after the turn was announced or never arrived",
        );

        Sweep::default().collect(&host, u64::MAX);
        assert!(handle.provider_parked());
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn a_settled_turn_with_a_pending_permission_keeps_its_provider() {
        if isolated_retained() {
            return;
        }
        let (host, mut request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        request.prompt = "BACKGROUND_PERMISSION".into();
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, _) = confirmed_conversation(&host, &path, &accepted);
        let handle = host.lock().unwrap().chats[&source.id].handle();
        assert_eq!(handle.requests().len(), 1);

        Sweep::default().collect(&host, u64::MAX);
        let requests = handle.requests();
        let [request] = requests.as_slice() else {
            panic!("the pending permission changed: {requests:?}");
        };
        assert!(handle.provider_process().unwrap().is_current());
        handle
            .command(chat::Command::Answer {
                request_id: request.id.clone(),
                action: "deny".into(),
                answers: Vec::new(),
            })
            .unwrap();
        let settled = Instant::now() + Duration::from_secs(5);
        while !handle.requests().is_empty() {
            assert!(
                Instant::now() < settled,
                "the fixture did not take the answer"
            );
            thread::sleep(Duration::from_millis(10));
        }
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    /// Its provider couldn't start again before a newer version is back.
    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn an_agent_that_needs_a_newer_version_keeps_its_idle_provider() {
        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, _) = confirmed_conversation(&host, &path, &accepted);
        at_rest(&host, source.id);
        agent_execution::registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .hold_for_newer(&accepted.agent.id.to_string());

        Sweep::default().collect(&host, u64::MAX);
        let (session, handle) = {
            let state = host.lock().unwrap();
            let record = &state.chats[&source.id];
            (record.current_session(), record.handle())
        };
        assert!(handle.provider_process().unwrap().is_current());
        // A window that opens the chat gets the one that runs.
        crate::host::chat::process(&host, 17, ClientRequest::ChatAttach { session }).unwrap();
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_timed_out_retirement_releases_the_chat_and_cannot_close_it_late() {
        use crate::pinned_process::PinnedProcess;

        struct ContinueHelper(PinnedProcess);
        impl Drop for ContinueHelper {
            fn drop(&mut self) {
                let _ = self.0.signal(libc::SIGCONT);
            }
        }

        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let authority = Authority::default();
        let accepted = agent_execution::submit(&host, &authority, request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, _) = confirmed_conversation(&host, &path, &accepted);
        let handle = host.lock().unwrap().chats[&source.id].handle();
        let holder = handle.actor_identity().unwrap().record.holder;
        let provider = handle.provider_process().unwrap();
        let helper = ContinueHelper(PinnedProcess::open(holder.pid as u32).unwrap());
        assert!(holder.is_current());
        assert!(helper.0.signal(libc::SIGSTOP).unwrap());
        let status_file = format!("/proc/{}/status", holder.pid);
        let until = Instant::now() + Duration::from_secs(2);
        while !std::fs::read_to_string(&status_file)
            .unwrap()
            .contains("State:\tT")
        {
            assert!(Instant::now() < until, "the helper did not stop");
            thread::sleep(Duration::from_millis(10));
        }
        let mut sweep = Sweep::default();
        sweep.collect(&host, u64::MAX);
        {
            let state = host.lock().unwrap();
            assert!(!state.chat_spawning.contains_key(&source.id));
            assert!(!state.retiring_providers.contains_key(&source.id));
            assert!(state.chat_availability(source.id) == super::super::Availability::Retiring);
        }
        assert!(agent_execution::begin_courier_work(&host, source.id, &handle).is_none());
        assert!(sweep.retry_at[&source.id] > Instant::now() + CHECK_INTERVAL);
        let _courier = agent_execution::mailbox::Courier::start(&host).unwrap();
        let (followup, start) = agent_execution::prompt(
            &host,
            &authority,
            Submit {
                name: None,
                destination: Destination::Existing(accepted.agent.id),
                prompt: "Continue after the timed-out retirement".into(),
                idempotency_key: "after-retirement-timeout".into(),
            },
            false,
        )
        .unwrap();
        assert_eq!(start, Start::Queued { behind: None });
        drop(helper);

        assert_eq!(settled(&host, followup.run.id).state, State::Succeeded);
        assert!(provider.is_current(), "an expired request stopped Claude");
        assert!(
            host.lock().unwrap().chat_availability(source.id)
                == super::super::Availability::Running
        );
        sweep.collect(&host, u64::MAX);
        assert!(provider.is_current(), "retried before the chat's backoff");
        crate::host::chat::process(&host, 17, ClientRequest::ChatAttach { session: source })
            .unwrap();
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retirement_reaps_work_detached_by_an_unattended_agent() {
        use crate::agent_execution::Origin;
        use crate::daemon::holder_registry::Process;

        if isolated_retained() {
            return;
        }
        let (host, mut request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        request.prompt = "START_DETACHED_WORK".into();
        let registry = agent_execution::registry(&host).unwrap();
        let accepted = registry
            .lock()
            .unwrap()
            .submit_agent(&Origin::Browser, &request, agent_execution::now())
            .unwrap();
        agent_execution::dispatch_accepted(&host, accepted.clone()).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, _) = confirmed_conversation(&host, &path, &accepted);
        let pid_file = path.parent().unwrap().join("detached-pid");
        let until = Instant::now() + Duration::from_secs(5);
        let detached = loop {
            if let Some(pid) = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|pid| pid.trim().parse().ok())
            {
                break Process::read(pid).unwrap();
            }
            assert!(Instant::now() < until, "the detached fixture did not start");
            thread::sleep(Duration::from_millis(10));
        };

        Sweep::default().collect(&host, u64::MAX);
        assert!(
            host.lock().unwrap().chats[&source.id]
                .handle()
                .provider_parked()
        );
        assert!(
            detached.reaped(),
            "unattended detached work outlived retirement"
        );
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn a_visible_chat_parks_and_refuses_fresh_input_before_delivery() {
        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        host.services().set_chat_deliveries(Some(Arc::new(
            chat::runtime::Deliveries::in_memory().unwrap(),
        )));
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, _) = confirmed_conversation(&host, &path, &accepted);
        std::fs::write(
            path.parent().unwrap().join("context-usage"),
            r#"{"totalTokens":424242,"maxTokens":1000000}"#,
        )
        .unwrap();
        let handle = host.lock().unwrap().chats[&source.id].handle();
        let provider = handle.provider_process().unwrap();
        let client = 17;
        crate::host::chat::process(
            &host,
            client,
            ClientRequest::ChatAttach {
                session: source.clone(),
            },
        )
        .unwrap();
        crate::host::chat::process(
            &host,
            client,
            ClientRequest::ChatVisibility {
                chat_id: source.id,
                visible: true,
            },
        )
        .unwrap();

        let mut sweep = Sweep::default();
        let admitted = agent_execution::admit_chat_input(&host, source.id, &handle).unwrap();
        sweep.collect(&host, u64::MAX);
        assert!(provider.is_current());
        // Opening the pane asks Claude for context usage. Its reply can
        // advance the actor generation while an idle close is being reserved.
        agent_execution::tests::eventually(
            || {
                handle.usage().context_tokens == 424242
                    && handle.check_update_readiness().unwrap()
                        == chat::runtime::UpdateReadiness::Idle
            },
            "the visible pane's initial context request did not settle",
        );
        admitted.finish(false);

        sweep.collect(&host, u64::MAX);
        assert!(handle.provider_parked());
        assert!(provider.reaped());
        let snapshot = handle.snapshot(None).unwrap();
        assert!(snapshot.exited && snapshot.provider_parked);
        let refusal = crate::host::chat::process(
            &host,
            client,
            ClientRequest::ChatDeliver {
                chat_id: source.id,
                command: chat::Command::Prompt {
                    text: "This reaches only the resumed provider".into(),
                    attachments: Vec::new(),
                    mode: chat::PromptMode::Send,
                },
                delivery: chat::DeliveryKey::new_v4(),
            },
        )
        .unwrap_err();
        assert_eq!(refusal.code, ProtocolErrorCode::NotAdmitted, "{refusal:?}");
        assert_eq!(refusal.message, chat::failure::PARKED_BEFORE_INPUT);
        assert_eq!(
            std::fs::read_to_string(path.parent().unwrap().join("prompts"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn a_phone_keeps_following_a_parked_chat_and_resumes_it_by_name() {
        use crate::{
            control::{ControlClient, ControlError},
            terminal_ipc::{MobileWatch, ServerMessage},
        };

        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, conversation) = confirmed_conversation(&host, &path, &accepted);
        let handle = host.lock().unwrap().chats[&source.id].handle();
        let (watching, opening) = (17, 18);
        let topic = MobileWatch::Conversation(source.id);
        let attach = |client| {
            crate::host::chat::process(
                &host,
                client,
                ClientRequest::ChatAttach {
                    session: source.clone(),
                },
            )
            .unwrap();
            host.lock().unwrap().watch_mobile(client, topic)
        };
        let phone = host.lock().unwrap().register_client(watching);
        attach(watching).unwrap();

        agent_execution::tests::eventually(
            || {
                Sweep::default().collect(&host, u64::MAX);
                handle.provider_parked()
            },
            "the followed chat's provider did not park",
        );
        phone.close_after_drain();
        assert!(
            !std::iter::from_fn(|| phone.pop()).any(|frame| matches!(
                frame.into_message(),
                ServerMessage::MobileChanged { topic: ended } if ended == topic
            )),
            "letting the idle provider go ended the phone's watch"
        );
        let _later = host.lock().unwrap().register_client(opening);
        attach(opening).expect("a parked chat can be opened on the phone");

        let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let shared = Arc::clone(&host);
        let server =
            std::thread::spawn(move || crate::host::client::serve_fixture_user(peer, 19, shared));
        let mut control = ControlClient::from_stream(stream).unwrap();
        let ended = |answer: Result<_, ControlError>| {
            matches!(
                answer,
                Err(ControlError::Remote {
                    code: ProtocolErrorCode::TerminalNotFound,
                    ..
                })
            )
        };
        assert!(ended(control.hosted_chat(TerminalId::new(), true)));
        let found = control.hosted_chat(source.id, false).unwrap().unwrap();
        assert_eq!(found.id, source.id);
        assert!(
            handle.provider_parked(),
            "finding a chat must not resume it"
        );

        let resumed = control.hosted_chat(source.id, true).unwrap().unwrap();
        assert_eq!(
            resumed.launch.session_id.as_deref(),
            Some(conversation.as_str())
        );
        let running = host.lock().unwrap().chats[&resumed.id].handle();
        assert!(running.is_ready() && running.provider_running());
        assert_ne!(resumed.id, source.id);
        assert!(ended(control.hosted_chat(source.id, false)));
        // A message that was on its way as it was resumed goes there too.
        let late = control.hosted_chat(source.id, true).unwrap().unwrap();
        assert_eq!(late.id, resumed.id);
        // Asked again, it answers with what already runs.
        let again = control.hosted_chat(resumed.id, true).unwrap().unwrap();
        assert_eq!(again.id, resumed.id);
        for (file, lines) in [("spawns", 2), ("prompts", 1)] {
            assert_eq!(
                std::fs::read_to_string(path.parent().unwrap().join(file))
                    .unwrap()
                    .lines()
                    .count(),
                lines,
                "{file}"
            );
        }
        drop(control);
        server.join().unwrap();
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn a_phone_lists_an_ended_chat_while_a_pane_shows_it_and_resumes_it_by_name() {
        use crate::{
            agent_execution::Placement,
            control::{ControlClient, ControlError},
            model::{CardId, CardKind, ChannelId},
            terminal_ipc::MobileWatch,
            workspace_model::{ModelEdit, views::Pane},
        };

        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let project = path.parent().unwrap().join("project");
        let accepted =
            agent_execution::submit(&host, &Authority::default(), request.clone()).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, conversation) = confirmed_conversation(&host, &path, &accepted);
        let handle = host.lock().unwrap().chats[&source.id].handle();
        let exiting = agent_execution::submit(
            &host,
            &Authority::default(),
            Submit {
                destination: Destination::Existing(accepted.agent.id),
                prompt: "EXIT_NOW".into(),
                idempotency_key: "exit".into(),
                ..request
            },
        )
        .unwrap();
        settled(&host, exiting.run.id);
        agent_execution::tests::eventually(|| handle.is_completed(), "the provider never exited");
        assert!(!handle.provider_parked());

        let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let shared = Arc::clone(&host);
        let server =
            std::thread::spawn(move || crate::host::client::serve_fixture_user(peer, 19, shared));
        let mut control = ControlClient::from_stream(stream).unwrap();
        let listed = || {
            agent_execution::sessions_for_phone(&host, &Authority::default())
                .unwrap()
                .into_iter()
                .find(|member| member.session.id == source.id)
        };

        // No pane shows it, so it has ended for the phone too.
        assert_eq!(listed(), None);
        for resume in [false, true] {
            assert!(matches!(
                control.hosted_chat(source.id, resume),
                Err(ControlError::Remote {
                    code: ProtocolErrorCode::TerminalNotFound,
                    ..
                })
            ));
        }

        let channel = ChannelId::new();
        {
            let model = agent_execution::registry(&host).unwrap();
            let mut model = model.lock().unwrap();
            model
                .apply(&ModelEdit::CreateChannel {
                    id: channel,
                    repository: project.clone(),
                    title: "Login".into(),
                    title_source: Default::default(),
                    checkout: None,
                })
                .unwrap();
            model
                .apply(&ModelEdit::SeedView {
                    scope: Placement::Channel(channel),
                    closed: vec![],
                    panes: vec![Pane {
                        id: CardId::from_uuid(accepted.agent.id.as_uuid()),
                        title: "Worker".into(),
                        user_title: None,
                        agent_title: None,
                        pending_terminal_start: false,
                        width_fraction: 1.0,
                        kind: CardKind::Chat(source.clone()),
                        scope: Some(project),
                    }],
                })
                .unwrap();
        }
        let member = listed().expect("a pane shows the ended chat");
        assert!(!member.exited, "a message goes on with it: {member:?}");
        let found = control.hosted_chat(source.id, false).unwrap().unwrap();
        assert_eq!(found.id, source.id);
        let watching = 17;
        let _phone = host.lock().unwrap().register_client(watching);
        crate::host::chat::process(
            &host,
            watching,
            ClientRequest::ChatAttach {
                session: source.clone(),
            },
        )
        .unwrap();
        host.lock()
            .unwrap()
            .watch_mobile(watching, MobileWatch::Conversation(source.id))
            .expect("an ended chat can be opened on the phone");
        assert!(
            handle.is_completed(),
            "listing and opening a chat must not start its agent"
        );

        // A stale view of a parked chat cannot authorize a fresh start.
        assert!(matches!(
            control.hosted_chat(source.id, true),
            Err(ControlError::Remote {
                code: ProtocolErrorCode::NotAdmitted,
                ..
            })
        ));
        assert!(matches!(
            control.restart_hosted_chat(source.id, "unrelated"),
            Err(ControlError::Remote {
                code: ProtocolErrorCode::NotAdmitted,
                ..
            })
        ));

        // The first replacement exits before confirming the conversation.
        // The watch still names the original chat and can send again.
        std::fs::write(path.parent().unwrap().join("refuse-start-once"), "").unwrap();
        let refusal = control
            .restart_hosted_chat(source.id, &conversation)
            .unwrap_err();
        assert!(
            matches!(
                refusal,
                ControlError::Remote {
                    code: ProtocolErrorCode::NotAdmitted,
                    ..
                }
            ),
            "{refusal:?}"
        );
        assert!(listed().is_some_and(|member| !member.exited));
        assert!(host.watchers().mobile_follows(source.id));
        assert_eq!(
            control.hosted_chat(source.id, false).unwrap().unwrap().id,
            source.id
        );
        let resumed = control
            .restart_hosted_chat(source.id, &conversation)
            .unwrap()
            .unwrap()
            .session;
        assert_ne!(resumed.id, source.id);
        assert!(!host.lock().unwrap().chats.contains_key(&source.id));
        assert!(!host.watchers().mobile_follows(source.id));
        assert_eq!(listed(), None);
        assert_eq!(
            resumed.launch.session_id.as_deref(),
            Some(conversation.as_str())
        );
        let running = host.lock().unwrap().chats[&resumed.id].handle();
        assert!(running.is_ready() && running.provider_running());
        assert_eq!(
            std::fs::read_to_string(path.parent().unwrap().join("spawns"))
                .unwrap()
                .lines()
                .count(),
            3
        );
        drop(control);
        server.join().unwrap();
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn a_prompt_racing_an_idle_close_reopens_the_same_conversation_once() {
        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let authority = Authority::default();
        let accepted = agent_execution::submit(&host, &authority, request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, conversation) = confirmed_conversation(&host, &path, &accepted);
        let handle = host.lock().unwrap().chats[&source.id].handle();
        assert!(handle.actor_identity().is_some());
        let process = handle.provider_process().unwrap();
        let expiry = deadline(handle.finished_at().unwrap(), None);
        let registry = agent_execution::registry(&host).unwrap();
        let mut sweep = Sweep::default();

        sweep.collect(&host, expiry - 1);
        assert!(process.is_current());
        {
            let gate = agent_execution::start_gate(&host, accepted.agent.id);
            let _starting = gate.lock().unwrap();
            sweep.collect(&host, expiry);
            assert!(process.is_current());
        }
        {
            let work = agent_execution::begin_courier_work(&host, source.id, &handle).unwrap();
            sweep.collect(&host, expiry);
            assert!(process.is_current());
            work.finish(false);
        }

        let candidate = {
            let state = host.lock().unwrap();
            idle_candidate(&state, source.id, &state.chats[&source.id]).unwrap()
        };
        let retirement = Retirement::reserve(&host, &registry, candidate, expiry, expiry).unwrap();
        let _courier = agent_execution::mailbox::Courier::start(&host).unwrap();
        assert!(agent_execution::begin_courier_work(&host, source.id, &handle).is_none());
        let (followup, start) = agent_execution::prompt(
            &host,
            &authority,
            Submit {
                name: None,
                destination: Destination::Existing(accepted.agent.id),
                prompt: "Continue the original conversation".into(),
                idempotency_key: "after-idle-close".into(),
            },
            false,
        )
        .unwrap();
        assert_eq!(start, Start::Queued { behind: None });
        assert!(retirement.close(&host));
        assert!(handle.is_completed(), "idle provider kept its slot");
        assert!(process.reaped(), "idle provider was left behind");
        drop(retirement);

        assert_eq!(settled(&host, followup.run.id).state, State::Succeeded);
        let (reopened, _) = confirmed_conversation(&host, &path, &followup);
        assert_eq!(
            reopened.launch.session_id.as_deref(),
            Some(conversation.as_str())
        );
        let root = path.parent().unwrap();
        for file in ["spawns", "prompts"] {
            assert_eq!(
                std::fs::read_to_string(root.join(file))
                    .unwrap()
                    .lines()
                    .count(),
                2
            );
        }
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn a_parked_author_gets_exact_feedback_posted_during_and_after_retirement() {
        use crate::{
            agent::ActivityState,
            agent_execution::{Lineage, mailbox::State as MessageState},
            candidates::{Author, FeedbackDelivery},
            model::MessageId,
        };

        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let root = path.parent().unwrap();
        std::fs::write(root.join("capture-user-frames"), "").unwrap();
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, conversation) = confirmed_conversation(&host, &path, &accepted);
        let registry = agent_execution::registry(&host).unwrap();
        let author = Author {
            session: source.id,
            lineage: registry
                .lock()
                .unwrap()
                .session_lineage(source.id)
                .unwrap()
                .unwrap_or(Lineage(source.id)),
            channel: None,
            transcript_item: None,
            identity: None,
        };
        let send = |text: &str| {
            let key = uuid::Uuid::new_v4();
            let message = MessageId::from_uuid(key);
            assert_eq!(
                agent_execution::candidates::deliver_author(
                    &host,
                    &author,
                    None,
                    key,
                    &agent_execution::candidates::FeedbackText::plain(text),
                )
                .unwrap(),
                FeedbackDelivery::Sent { message },
            );
            message
        };
        let spare = {
            let state = host.lock().unwrap();
            idle_candidate(&state, source.id, &state.chats[&source.id]).unwrap()
        };
        let retirement = Retirement::reserve(&host, &registry, spare, u64::MAX, u64::MAX).unwrap();
        let during = "Candidate A\n\nPlease confirm feedback sent while retiring.";
        let first = send(during);
        assert!(retirement.close(&host));
        drop(retirement);

        let sessions = agent_execution::live_sessions(&host);
        let parked = sessions
            .iter()
            .find(|session| session.id == source.id)
            .unwrap();
        assert_eq!(parked.state, ActivityState::Idle);
        assert!(!parked.exited);
        assert!(!parked.chat.as_ref().unwrap().provider_running());
        let after = "Candidate A\n\nPlease confirm feedback sent after retirement.";
        let second = send(after);
        for id in [first, second] {
            assert_eq!(
                registry.lock().unwrap().message(id).unwrap().unwrap().state,
                MessageState::Pending,
            );
        }

        let _courier = agent_execution::mailbox::Courier::start(&host).unwrap();
        let received_by = Instant::now() + Duration::from_secs(10);
        let successor = loop {
            let received = {
                let store = registry.lock().unwrap();
                [first, second].map(|id| store.message(id).unwrap().unwrap())
            };
            if received
                .iter()
                .all(|message| message.state == MessageState::Delivered)
            {
                assert_eq!(received[0].to.session, received[1].to.session);
                let captured = std::fs::read_to_string(root.join("user-frames")).unwrap();
                if captured.lines().count() >= 3 {
                    break received[0].to.session.unwrap();
                }
            }
            assert!(
                Instant::now() < received_by,
                "the parked author did not receive both messages"
            );
            thread::sleep(Duration::from_millis(10));
        };
        assert_ne!(successor, source.id);
        let (reopened, _) = confirmed_conversation(&host, &path, &accepted);
        assert_eq!(reopened.id, successor);
        assert_eq!(
            reopened.launch.session_id.as_deref(),
            Some(conversation.as_str())
        );
        let captured = std::fs::read_to_string(root.join("user-frames")).unwrap();
        let messages: Vec<serde_json::Value> = captured
            .lines()
            .skip(1)
            .map(|frame| serde_json::from_str(frame).unwrap())
            .collect();
        assert_eq!(messages.len(), 2);
        for (message, expected) in messages.iter().zip([during, after]) {
            assert_eq!(message["origin"]["kind"], "human");
            assert_eq!(
                message["message"]["content"],
                serde_json::json!([{"type": "text", "text": expected}]),
            );
        }
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn a_compaction_reopens_a_parked_provider() {
        use crate::agent_execution::{CompactionState, Operation, Reply};

        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let root = path.parent().unwrap();
        std::fs::write(root.join("compact-provider"), "").unwrap();
        let authority = Authority::default();
        let accepted = agent_execution::submit(&host, &authority, request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, conversation) = confirmed_conversation(&host, &path, &accepted);
        Sweep::default().collect(&host, u64::MAX);
        assert!(
            host.lock().unwrap().chats[&source.id]
                .handle()
                .provider_parked()
        );

        let _courier = agent_execution::mailbox::Courier::start(&host).unwrap();
        let Reply::TrackedCompaction(compaction) = agent_execution::process(
            &host,
            authority.clone(),
            Operation::CompactTracked(source.id.to_string()),
        )
        .unwrap() else {
            panic!("the daemon did not return a tracked compaction");
        };
        let request = compaction.request.unwrap();
        let finished_by = Instant::now() + Duration::from_secs(10);
        loop {
            let Reply::TrackedCompaction(compaction) = agent_execution::process(
                &host,
                authority.clone(),
                Operation::CompactionStatus(request),
            )
            .unwrap() else {
                panic!("the daemon did not return the compaction status");
            };
            match compaction.compaction.state {
                CompactionState::Completed => break,
                CompactionState::Queued | CompactionState::Submitted => {}
                state => panic!("the reopened provider did not compact: {state:?}"),
            }
            assert!(
                Instant::now() < finished_by,
                "the reopened provider did not compact"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let (reopened, _) = confirmed_conversation(&host, &path, &accepted);
        assert_ne!(reopened.id, source.id);
        assert_eq!(
            reopened.launch.session_id.as_deref(),
            Some(conversation.as_str())
        );
        assert_eq!(
            std::fs::read_to_string(root.join("compactions")).unwrap(),
            "compact\n"
        );
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    /// The gate of `agent`'s starts after one panicked, which poisons it and
    /// holds it no longer. It is forgotten once nobody has it, so keep it.
    fn panicked_start(host: &SharedHost, agent: crate::model::AgentId) -> Arc<Mutex<()>> {
        let gate = agent_execution::start_gate(host, agent);
        let starting = Arc::clone(&gate);
        thread::spawn(move || {
            let _start = starting.lock().unwrap();
            panic!("a start fails");
        })
        .join()
        .unwrap_err();
        assert!(gate.is_poisoned());
        gate
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn a_start_that_panicked_keeps_no_provider_from_making_room() {
        if isolated_retained() {
            return;
        }
        let (host, request, _path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        let done = settled(&host, accepted.run.id);
        assert_eq!(done.state, State::Succeeded);
        let handle = {
            let mut state = host.lock().unwrap();
            state.native_chat_capacity = 1;
            assert_eq!(state.chats.len(), 1);
            state.chats.values().next().unwrap().handle()
        };
        let _gate = panicked_start(&host, accepted.agent.id);
        agent_execution::tests::eventually(
            || make_room(&host),
            "the idle provider did not make room",
        );
        assert!(handle.is_completed());
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn a_start_that_panicked_keeps_no_provider_from_parking_or_reopening() {
        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, conversation) = confirmed_conversation(&host, &path, &accepted);
        let handle = host.lock().unwrap().chats[&source.id].handle();
        let _gate = panicked_start(&host, accepted.agent.id);
        agent_execution::tests::eventually(
            || {
                Sweep::default().collect(&host, u64::MAX);
                handle.provider_parked()
            },
            "the idle provider did not park",
        );
        let (reopened, replacement) = agent_execution::reopen_parked(&host, source.id, &handle)
            .unwrap()
            .expect("nothing else starts the agent");
        assert_ne!(reopened, source.id);
        assert_eq!(
            replacement.confirmed_session_id().as_deref(),
            Some(conversation.as_str())
        );
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn a_parked_provider_restores_confirmed_settings_before_the_next_prompt() {
        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let root = path.parent().unwrap();
        std::fs::write(root.join("runtime-settings"), "").unwrap();
        let authority = Authority::default();
        let accepted = agent_execution::submit(&host, &authority, request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, conversation) = confirmed_conversation(&host, &path, &accepted);
        let handle = host.lock().unwrap().chats[&source.id].handle();
        let settings_applied = |snapshot: &chat::Snapshot| {
            snapshot.permission_mode.as_deref() == Some("acceptEdits")
                && snapshot
                    .fast_mode
                    .as_ref()
                    .is_some_and(|mode| mode.enabled())
                && snapshot.selected_model.as_deref() == Some("updated-model")
                && snapshot.reasoning.as_deref() == Some("high")
        };
        for command in [
            chat::Command::SetPermissionMode {
                mode: "acceptEdits".into(),
            },
            chat::Command::SetModel {
                model: "updated-model".into(),
                reasoning: Some("high".into()),
            },
            chat::Command::SetFastMode { enabled: true },
        ] {
            handle.command(command).unwrap();
        }
        let confirm_by = Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = handle.snapshot(None).unwrap();
            if snapshot.ready && !snapshot.busy && settings_applied(&snapshot) {
                break;
            }
            assert!(
                Instant::now() < confirm_by,
                "fixture did not confirm runtime settings: mode={:?}, fast={:?}, model={:?}, effort={:?}",
                snapshot.permission_mode,
                snapshot.fast_mode,
                snapshot.selected_model,
                snapshot.reasoning,
            );
            thread::sleep(Duration::from_millis(10));
        }
        park_after_settings(&host, &handle);
        let frames = root.join("settings-frames");
        std::fs::write(&frames, "").unwrap();

        let (next, _) = agent_execution::prompt(
            &host,
            &authority,
            Submit {
                name: None,
                destination: Destination::Existing(accepted.agent.id),
                prompt: "Continue with the active settings".into(),
                idempotency_key: "carry-settings".into(),
            },
            false,
        )
        .unwrap();
        assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
        let (reopened, resumed_conversation) = confirmed_conversation(&host, &path, &next);
        assert_eq!(resumed_conversation, conversation);
        assert_eq!(reopened.launch.recipe, source.launch.recipe);
        let reopened_handle = host.lock().unwrap().chats[&reopened.id].handle();
        assert!(settings_applied(&reopened_handle.snapshot(None).unwrap()));
        let received = std::fs::read_to_string(frames).unwrap();
        let before_prompt = received.split_once("first prompt").unwrap().0;
        for setting in [
            r#""model":"updated-model""#,
            r#""effortLevel":"high""#,
            r#""fastMode":true"#,
            r#""mode":"acceptEdits""#,
        ] {
            assert!(before_prompt.contains(setting), "{received}");
        }
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn a_parked_claude_chat_resumed_by_id_keeps_changed_settings() {
        use crate::agent_execution::{Operation, Reply};

        if isolated_retained() {
            return;
        }
        let (host, mut request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let root = path.parent().unwrap();
        std::fs::write(root.join("runtime-settings"), "").unwrap();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = Some("acceptEdits".into());
        let authority = Authority::default();
        let accepted = agent_execution::submit(&host, &authority, request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, conversation) = confirmed_conversation(&host, &path, &accepted);
        let handle = host.lock().unwrap().chats[&source.id].handle();
        let settings_applied = |snapshot: &chat::Snapshot| {
            snapshot.permission_mode.as_deref() == Some("plan")
                && snapshot
                    .fast_mode
                    .as_ref()
                    .is_some_and(|mode| mode.enabled())
                && snapshot.selected_model.as_deref() == Some("updated-model")
                && snapshot.reasoning.as_deref() == Some("high")
        };
        for command in [
            chat::Command::SetPermissionMode {
                mode: "plan".into(),
            },
            chat::Command::SetModel {
                model: "updated-model".into(),
                reasoning: Some("high".into()),
            },
            chat::Command::SetFastMode { enabled: true },
        ] {
            handle.command(command).unwrap();
        }
        let confirm_by = Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = handle.snapshot(None).unwrap();
            if snapshot.ready && !snapshot.busy && settings_applied(&snapshot) {
                break;
            }
            assert!(
                Instant::now() < confirm_by,
                "fixture did not confirm updated settings: mode={:?}, fast={:?}, model={:?}, effort={:?}",
                snapshot.permission_mode,
                snapshot.fast_mode,
                snapshot.selected_model,
                snapshot.reasoning,
            );
            thread::sleep(Duration::from_millis(10));
        }
        park_after_settings(&host, &handle);

        let Reply::Resumed(resumed) =
            agent_execution::process(&host, authority, Operation::Resume(source.id.to_string()))
                .unwrap()
        else {
            panic!("expected resume reply for resting Claude chat");
        };
        assert!(!resumed.already_running);
        let reopened_handle = host.lock().unwrap().chats[&resumed.session].handle();
        agent_execution::tests::eventually(
            || {
                reopened_handle
                    .snapshot(None)
                    .is_some_and(|snapshot| snapshot.ready && settings_applied(&snapshot))
            },
            "resumed resting Claude chat did not keep settings changed after launch",
        );
        assert_eq!(
            reopened_handle.confirmed_session_id().as_deref(),
            Some(conversation.as_str())
        );
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_parked_codex_chat_resumed_by_id_keeps_changed_settings() {
        use crate::agent_execution::{Operation, Reply};

        if agent_execution::tests::isolated(
            "host::chat::capacity::provider_retirement::tests::a_parked_codex_chat_resumed_by_id_keeps_changed_settings",
        )
        .is_some()
        {
            return;
        }
        let (host, mut request, path) = fixture();
        let host_lease = lease(&host);
        let broker = notifications(&host);
        let root = path.parent().unwrap();
        let home = root.join("home/.codex");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("fixture-permissions.json"),
            r#"{"approvalPolicy":"never","sandbox":{"type":"dangerFullAccess"},"forgetsPermissions":true}"#,
        )
        .unwrap();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!();
        };
        spec.permission_mode = Some("never/danger-full-access".into());
        let (_, source, handle) = codex_agent(&host, request, root);
        at_rest(&host, source.id);
        assert_eq!(handle.permission_mode().as_deref(), Some("yolo"));
        agent_execution::tests::eventually(
            || {
                Sweep::default().collect(&host, u64::MAX);
                handle.provider_parked()
            },
            "Codex chat did not park",
        );
        // Change the setting while parked, then resume by exact ID.
        let choosing =
            agent_execution::continuation::choosing_mode(&host, source.id, "readOnly").unwrap();
        drop(choosing);

        let Reply::Resumed(resumed) = agent_execution::process(
            &host,
            Authority::default(),
            Operation::Resume(source.id.to_string()),
        )
        .unwrap() else {
            panic!("expected resume reply for resting Codex chat");
        };
        assert!(!resumed.already_running);
        let reopened = host.lock().unwrap().chats[&resumed.session].handle();
        agent_execution::tests::eventually(
            || reopened.permission_mode().as_deref() == Some("readOnly"),
            "resumed resting Codex chat did not keep settings changed after launch",
        );
        // Also verify a stopped Codex chat whose setting changed while running
        // keeps that setting when resumed by exact ID.
        choose_mode(&host, resumed.session, &reopened, "workspaceWrite");
        agent_execution::tests::eventually(
            || reopened.permission_mode().as_deref() == Some("workspaceWrite"),
            "Codex did not confirm updated setting before stopping",
        );
        choose_mode(&host, resumed.session, &reopened, "readOnly");
        agent_execution::tests::eventually(
            || reopened.permission_mode().as_deref() == Some("readOnly"),
            "Codex did not confirm narrower setting before stopping",
        );
        let current = host.lock().unwrap().chats[&resumed.session].current_session();
        crash_codex(
            &host,
            &current,
            &reopened,
            &crate::host::chat::CrashResume::Ready,
        );
        let Reply::Resumed(after_stop) = agent_execution::process(
            &host,
            Authority::default(),
            Operation::Resume(resumed.session.to_string()),
        )
        .unwrap() else {
            panic!("expected resume reply for stopped Codex chat");
        };
        assert!(!after_stop.already_running);
        let reopened_after_stop = host.lock().unwrap().chats[&after_stop.session].handle();
        agent_execution::tests::eventually(
            || reopened_after_stop.permission_mode().as_deref() == Some("readOnly"),
            "resumed stopped Codex chat did not keep settings changed while running",
        );
        // The daemon waits for chats that somebody still holds.
        drop(handle);
        drop(reopened);
        crate::host::finish_chat_shutdown(&host).unwrap();
        drop(broker);
        drop(host_lease);
    }

    /// An Antigravity chat runs under its own copy of the account's tool
    /// rules, so it goes on under that copy whatever the account allows by then.
    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn a_parked_antigravity_chat_keeps_its_settings_when_its_account_allows_more() {
        use agent_execution::tests::acp_mode;

        if isolated_retained() {
            return;
        }
        let (host, mut request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let root = path.parent().unwrap();
        acp_mode::install_fixture_scripts(root);
        acp_mode::install_fixture_provider(root, "agy", "agy");
        let account = crate::agent::antigravity::settings_path(None, &root.join("home"));
        std::fs::create_dir_all(account.parent().unwrap()).unwrap();
        std::fs::write(&account, r#"{"toolPermission":"strict"}"#).unwrap();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!();
        };
        spec.provider = Provider::Antigravity;
        spec.permission_mode = Some("plan".into());
        let authority = Authority::default();
        let accepted = agent_execution::submit(&host, &authority, request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, conversation) = confirmed_conversation(&host, &path, &accepted);
        let handle = host.lock().unwrap().chats[&source.id].handle();
        handle
            .command(chat::Command::SetModel {
                model: "gemini-3.8-flash".into(),
                reasoning: Some("medium".into()),
            })
            .unwrap();
        let has_its_settings = |handle: &Handle| {
            let snapshot = handle.snapshot(None).unwrap();
            snapshot.permission_mode.as_deref() == Some("plan")
                && snapshot.selected_model.as_deref() == Some("gemini-3.8-flash")
                && snapshot.reasoning.as_deref() == Some("medium")
                && handle.delegation_restrictions()
                    == [crate::agent_execution::permission::Restriction::StrictReview]
        };
        agent_execution::tests::eventually(
            || has_its_settings(&handle),
            "Antigravity did not confirm its settings",
        );
        park_after_settings(&host, &handle);

        std::fs::write(&account, r#"{"toolPermission":"always-proceed"}"#).unwrap();
        let (next, _) = agent_execution::prompt(
            &host,
            &authority,
            Submit {
                name: None,
                destination: Destination::Existing(accepted.agent.id),
                prompt: "Continue as before".into(),
                idempotency_key: "keep-antigravity-settings".into(),
            },
            false,
        )
        .unwrap();
        assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
        let (reopened, resumed) = confirmed_conversation(&host, &path, &next);
        assert_eq!(resumed, conversation);
        let reopened = host.lock().unwrap().chats[&reopened.id].handle();
        assert!(has_its_settings(&reopened));
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    /// One that bypasses permissions is paused as any other, and comes back
    /// bypassing them under the sandbox it had, though its account has none by
    /// then.
    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn a_parked_antigravity_chat_that_bypasses_permissions_keeps_its_sandbox() {
        use agent_execution::tests::acp_mode;

        if isolated_retained() {
            return;
        }
        let (host, mut request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let root = path.parent().unwrap();
        acp_mode::install_fixture_scripts(root);
        acp_mode::install_fixture_provider(root, "agy", "agy");
        let account = crate::agent::antigravity::settings_path(None, &root.join("home"));
        std::fs::create_dir_all(account.parent().unwrap()).unwrap();
        std::fs::write(&account, r#"{"enableTerminalSandbox":true}"#).unwrap();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!();
        };
        spec.provider = Provider::Antigravity;
        spec.permission_mode = Some(chat::ANTIGRAVITY_BYPASS.into());
        let authority = Authority::default();
        let accepted = agent_execution::submit(&host, &authority, request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, conversation) = confirmed_conversation(&host, &path, &accepted);
        let handle = host.lock().unwrap().chats[&source.id].handle();
        let has_its_settings = |handle: &Handle| {
            handle.snapshot(None).unwrap().permission_mode.as_deref()
                == Some(chat::ANTIGRAVITY_BYPASS)
                && handle.delegation_restrictions()
                    == [crate::agent_execution::permission::Restriction::Sandbox]
        };
        agent_execution::tests::eventually(
            || has_its_settings(&handle),
            "Antigravity did not confirm its settings",
        );
        park_after_settings(&host, &handle);

        std::fs::write(&account, "{}").unwrap();
        let (next, _) = agent_execution::prompt(
            &host,
            &authority,
            Submit {
                name: None,
                destination: Destination::Existing(accepted.agent.id),
                prompt: "Continue as before".into(),
                idempotency_key: "keep-antigravity-sandbox".into(),
            },
            false,
        )
        .unwrap();
        assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
        let (reopened, resumed) = confirmed_conversation(&host, &path, &next);
        assert_eq!(resumed, conversation);
        let reopened = host.lock().unwrap().chats[&reopened.id].handle();
        assert!(has_its_settings(&reopened));
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    /// A chat goes on under what its last helper ran it under. When that one was
    /// killed it left no record, and an older helper's may allow more than the
    /// person has allowed since.
    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn an_antigravity_chat_told_to_ask_still_asks_after_its_helper_was_killed() {
        use agent_execution::tests::{acp_mode, eventually};

        if isolated_retained() {
            return;
        }
        // The helper saves the choice, and the daemon reads it.
        chat::protocol::save_facts_in_this_test();
        let (host, mut request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let root = path.parent().unwrap();
        acp_mode::install_fixture_scripts(root);
        acp_mode::install_fixture_provider(root, "agy", "agy");
        let account = crate::agent::antigravity::settings_path(None, &root.join("home"));
        std::fs::create_dir_all(account.parent().unwrap()).unwrap();
        std::fs::write(&account, r#"{"toolPermission":"strict"}"#).unwrap();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!();
        };
        spec.provider = Provider::Antigravity;
        spec.permission_mode = Some("acceptEdits".into());
        let authority = Authority::default();
        let accepted = agent_execution::submit(&host, &authority, request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, conversation) = confirmed_conversation(&host, &path, &accepted);
        let in_mode = |handle: &Handle, mode: &str| {
            handle.snapshot(None).unwrap().permission_mode.as_deref() == Some(mode)
        };
        let first = host.lock().unwrap().chats[&source.id].handle();
        eventually(
            || in_mode(&first, "acceptEdits"),
            "Antigravity did not confirm its mode",
        );
        park_after_settings(&host, &first);

        let go_on = |key: &str| {
            let (next, _) = agent_execution::prompt(
                &host,
                &authority,
                Submit {
                    name: None,
                    destination: Destination::Existing(accepted.agent.id),
                    prompt: "Continue as before".into(),
                    idempotency_key: key.into(),
                },
                false,
            )
            .unwrap();
            assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
            let (session, resumed) = confirmed_conversation(&host, &path, &next);
            assert_eq!(resumed, conversation);
            host.lock().unwrap().chats[&session.id].handle()
        };
        let second = go_on("after-parking");
        assert!(in_mode(&second, "acceptEdits"));
        second
            .command(chat::Command::SetPermissionMode {
                mode: "default".into(),
            })
            .unwrap();
        eventually(
            || in_mode(&second, "default"),
            "Antigravity did not go back to asking",
        );

        let helper = second.actor_identity().unwrap().record;
        // SAFETY: the PID names this chat's own helper, which is still running
        // until this signal ends it.
        assert_eq!(unsafe { libc::kill(helper.holder.pid, libc::SIGKILL) }, 0);
        eventually(
            || !helper.holder.is_current() && !helper.root.is_current(),
            "the helper and its provider never exited",
        );
        eventually(|| second.lost_helper(), "the loss was never noticed");
        drop(second);
        assert!(!crate::host::chat::retained_actor::settle_lost_helpers(
            &host
        ));

        let third = go_on("after-the-kill");
        assert!(in_mode(&third, "default"));
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn outdated_actor_stays_until_long_idle_then_rotates_and_resumes_on_current_helper() {
        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let authority = Authority::default();
        let accepted = agent_execution::submit(&host, &authority, request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, conversation) = confirmed_conversation(&host, &path, &accepted);
        let (handle, holder, provider) = {
            let state = host.lock().unwrap();
            let record = &state.chats[&source.id];
            (
                record.handle(),
                record.handle().actor_identity().unwrap().record.holder,
                record.handle().provider_process().unwrap(),
            )
        };
        let _outdated = super::outdated_test_override::mark(source.id);
        let current = host.lock().unwrap().chats[&source.id].current_session();
        let handed = agent_execution::tests::HandedOver::record(&host, &current);

        at_rest(&host, source.id);

        // Even with stale terminal-origin metadata (no live terminal attached),
        // an outdated idle actor is eligible once it is due. Restore the real
        // helper's issued session before retiring so final receipt verification
        // matches the helper's actual issued source.
        {
            let mut state = host.lock().unwrap();
            let record = state.chats.get_mut(&source.id).unwrap();
            let recipe = record.session().launch.recipe.clone();
            let saved_terminal = record.with_session_mut(|session| {
                session.terminal.replace(Box::new(
                    crate::terminal_ipc::TerminalDescriptor::relaunchable(
                        TerminalId::new(),
                        recipe,
                        None,
                    )
                    .session,
                ))
            });
            let candidate = idle_candidate(&state, source.id, &state.chats[&source.id])
                .expect("stale terminal-origin metadata must not pin an outdated idle actor");
            assert!(candidate.outdated_actor);
            let now = agent_execution::now();
            assert!(
                !candidate.due(&state, now, now),
                "an update must not stop a provider that just finished"
            );
            assert!(candidate.due(&state, long_idle(), now));
            state
                .chats
                .get_mut(&source.id)
                .unwrap()
                .set_terminal(saved_terminal);
        }

        // The sweep after an update leaves it running.
        Sweep::default().collect(&host, agent_execution::now());
        assert!(!handle.is_completed());
        assert!(provider.is_current());

        // Once long idle, its provider stops, the outdated helper process exits,
        // and the close is recorded as deliberate.
        stop_outdated(&host, source.id, &handle);
        assert!(handle.is_completed());
        assert!(
            provider.reaped(),
            "outdated actor's provider was not stopped"
        );
        assert!(
            holder.reaped(),
            "outdated actor helper process was not reaped"
        );
        assert!(
            !host.lock().unwrap().chats.contains_key(&source.id),
            "rotated outdated actor must leave state.chats"
        );
        assert!(
            handed.closed_on_purpose(),
            "update verification must account for rotated outdated actors"
        );

        // Follow-up work seamlessly resumes the exact conversation on a new helper.
        let (next, _) = agent_execution::prompt(
            &host,
            &authority,
            Submit {
                name: None,
                destination: Destination::Existing(accepted.agent.id),
                prompt: "Continue after rotating the outdated helper".into(),
                idempotency_key: "after-outdated-rotation".into(),
            },
            false,
        )
        .unwrap();
        assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
        let (reopened, resumed_conversation) = confirmed_conversation(&host, &path, &next);
        assert_eq!(resumed_conversation, conversation);
        assert_ne!(reopened.id, source.id);
        assert!(
            !super::is_outdated_actor(&host.lock().unwrap().chats[&reopened.id]),
            "reopened helper must run on the current daemon version"
        );
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn outdated_actor_stops_while_subscribed_and_reaps_helper_once_detached() {
        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let authority = Authority::default();
        let accepted = agent_execution::submit(&host, &authority, request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, _) = confirmed_conversation(&host, &path, &accepted);
        let (handle, holder, provider) = {
            let mut state = host.lock().unwrap();
            let record = state.chats.get_mut(&source.id).unwrap();
            record.stream().subscribers.insert(42, true);
            (
                record.handle(),
                record.handle().actor_identity().unwrap().record.holder,
                record.handle().provider_process().unwrap(),
            )
        };
        let _outdated = super::outdated_test_override::mark(source.id);

        // Even while visible to a subscriber, the outdated provider stops and
        // frees its capacity slot; the helper stays attached until detach.
        stop_outdated(&host, source.id, &handle);
        assert!(
            provider.reaped(),
            "visible outdated provider must still stop"
        );
        assert!(handle.is_completed());
        assert!(
            !super::holding(&host.lock().unwrap(), &source.id),
            "stopped outdated actor must not hold a capacity slot"
        );
        assert!(holder.is_current(), "subscribed helper stays until detach");

        // Once the subscriber detaches, the next sweep exits the old helper too.
        host.lock()
            .unwrap()
            .chats
            .get_mut(&source.id)
            .unwrap()
            .stream()
            .subscribers
            .clear();
        Sweep::default().collect(&host, agent_execution::now());
        assert!(
            holder.reaped(),
            "detached outdated helper must exit on the next sweep"
        );
        assert!(!host.lock().unwrap().chats.contains_key(&source.id));
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn outdated_actor_preserves_pending_permission_and_active_work() {
        if isolated_retained() {
            return;
        }
        let (host, mut request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        request.prompt = "BACKGROUND_PERMISSION".into();
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, _) = confirmed_conversation(&host, &path, &accepted);
        let handle = host.lock().unwrap().chats[&source.id].handle();
        let _outdated = super::outdated_test_override::mark(source.id);
        assert_eq!(handle.requests().len(), 1);

        Sweep::default().collect(&host, long_idle());
        assert!(
            handle.provider_process().unwrap().is_current(),
            "outdated actor with a pending permission must never be retired"
        );
        let requests = handle.requests();
        let [pending] = requests.as_slice() else {
            panic!("pending permission disappeared");
        };
        handle
            .command(chat::Command::Answer {
                request_id: pending.id.clone(),
                action: "deny".into(),
                answers: Vec::new(),
            })
            .unwrap();
        let settled = Instant::now() + Duration::from_secs(5);
        while !handle.requests().is_empty() {
            assert!(Instant::now() < settled, "fixture did not take answer");
            thread::sleep(Duration::from_millis(10));
        }
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn legacy_outdated_actor_uses_try_stop_if_idle_and_reaps_helper() {
        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let authority = Authority::default();
        let accepted = agent_execution::submit(&host, &authority, request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, conversation) = confirmed_conversation(&host, &path, &accepted);
        let (handle, holder, provider) = {
            let state = host.lock().unwrap();
            let record = &state.chats[&source.id];
            (
                record.handle(),
                record.handle().actor_identity().unwrap().record.holder,
                record.handle().provider_process().unwrap(),
            )
        };
        let _outdated = super::outdated_test_override::mark_legacy(source.id);

        // Exercises the `!supports_provider_retirement()` (`try_stop_if_idle`)
        // branch used for 0.2.9-era helpers, then reaps the helper process.
        stop_outdated(&host, source.id, &handle);
        assert!(handle.is_completed());
        assert!(!handle.provider_parked());
        assert!(
            provider.reaped(),
            "legacy outdated provider was not stopped"
        );
        assert!(holder.reaped(), "legacy outdated helper was not reaped");
        assert!(!host.lock().unwrap().chats.contains_key(&source.id));

        let (next, _) = agent_execution::prompt(
            &host,
            &authority,
            Submit {
                name: None,
                destination: Destination::Existing(accepted.agent.id),
                prompt: "Continue after legacy outdated helper rotation".into(),
                idempotency_key: "after-legacy-outdated-rotation".into(),
            },
            false,
        )
        .unwrap();
        assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
        assert_eq!(confirmed_conversation(&host, &path, &next).1, conversation);
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn outdated_actor_rejects_unconfirmed_session_and_returning_terminal() {
        if isolated_retained() {
            return;
        }
        let (host, request, path) = fixture();
        let _lease = lease(&host);
        let _notifications = notifications(&host);
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let (source, _) = confirmed_conversation(&host, &path, &accepted);
        let _outdated = super::outdated_test_override::mark(source.id);
        at_rest(&host, source.id);

        {
            let mut state = host.lock().unwrap();
            state
                .chats
                .get_mut(&source.id)
                .unwrap()
                .set_returning_terminal(true);
            assert!(
                idle_candidate(&state, source.id, &state.chats[&source.id]).is_none(),
                "outdated actor returning to a terminal must never be selected"
            );
            state
                .chats
                .get_mut(&source.id)
                .unwrap()
                .set_returning_terminal(false);
            assert!(idle_candidate(&state, source.id, &state.chats[&source.id]).is_some());

            // An unconfirmed retained actor (no confirmed_session_id) must never
            // be selected by either idle_candidate or exited_outdated_candidate.
            let unconfirmed_id = TerminalId::new();
            let _unconfirmed_outdated = super::outdated_test_override::mark(unconfirmed_id);
            let mut unconfirmed_session = source.clone();
            unconfirmed_session.id = unconfirmed_id;
            unconfirmed_session.launch.session_id = None;
            let unconfirmed_record = {
                let __exec_instance = uuid::Uuid::new_v4();
                let __session = unconfirmed_session;
                let __handle = Handle::fixture_ended_remote();
                let __stream = crate::host::chat::presentation::ChatStream::shared(
                    __handle.clone(),
                    __exec_instance,
                    &__session,
                    BTreeMap::new(),
                    BTreeMap::new(),
                );
                Record {
                    console_recipe: None,
                    paired_terminal: None,
                    source_process: None,
                    completion_observed: true,
                    stream: __stream,
                }
            };
            assert!(unconfirmed_record.handle().confirmed_session_id().is_none());
            assert!(idle_candidate(&state, unconfirmed_id, &unconfirmed_record).is_none());
            assert!(
                exited_outdated_candidate(&state, unconfirmed_id, &unconfirmed_record).is_none()
            );
        }
        crate::host::finish_chat_shutdown(&host).unwrap();
    }

    #[test]
    fn immediate_helper_replacement_decision_matrix() {
        use crate::daemon::holder_registry::{
            BuildIdentity, Kind, Process, RETAINED_WATCH_HANDSHAKE_CAPABILITY, Record,
        };

        let process = Process::read(std::process::id() as i32).unwrap();
        let make = |version: Option<&str>, caps: &[&str]| Record {
            version: 4,
            build: version.map(|version| BuildIdentity {
                version: version.into(),
                commit: None,
                capabilities: caps.iter().map(|cap| (*cap).into()).collect(),
            }),
            kind: Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: crate::daemon::read_boot_id().unwrap(),
            terminal: TerminalId::new(),
            holder: process.clone(),
            root: process.clone(),
        };

        let pre_fix_19 = make(Some("0.2.19"), &[]);
        let pre_fix_18 = make(Some("0.2.18"), &[]);
        let pre_fix_none = make(None, &[]);
        let fixed_20 = make(Some("0.2.20"), &[]);
        let fixed_21 = make(Some("0.2.21"), &[]);
        let fixed_cap = make(Some("0.2.19"), &[RETAINED_WATCH_HANDSHAKE_CAPABILITY]);

        // On Linux, nothing changes regardless of helper version or turn state.
        for record in [
            &pre_fix_19,
            &pre_fix_18,
            &pre_fix_none,
            &fixed_20,
            &fixed_21,
            &fixed_cap,
        ] {
            for turn_active in [false, true] {
                assert_eq!(
                    immediate_helper_replacement(record, false, turn_active),
                    ImmediateHelperReplacement::Normal
                );
            }
        }

        // On macOS, pre-#11296 helpers replace immediately when idle and wait
        // when a turn is active.
        for record in [&pre_fix_19, &pre_fix_18, &pre_fix_none] {
            assert_eq!(
                immediate_helper_replacement(record, true, false),
                ImmediateHelperReplacement::ReplaceNow
            );
            assert_eq!(
                immediate_helper_replacement(record, true, true),
                ImmediateHelperReplacement::WaitForTurnEnd
            );
        }

        // On macOS, 0.2.20+ helpers and helpers advertising the handshake
        // capability stay on the normal prompt-cache idle schedule.
        for record in [&fixed_20, &fixed_21, &fixed_cap] {
            for turn_active in [false, true] {
                assert_eq!(
                    immediate_helper_replacement(record, true, turn_active),
                    ImmediateHelperReplacement::Normal
                );
            }
        }

        // Candidate::due bypasses prompt-cache idle wait only when replace_immediately is set.
        let host = service::test_host();
        let state = host.lock().unwrap();
        let now = agent_execution::now();
        let make_candidate = |replace_immediately| Candidate {
            id: TerminalId::new(),
            instance: uuid::Uuid::new_v4(),
            provider: Provider::Claude,
            handle: Handle::fixture_ended_remote(),
            generation: 1,
            finished_at: Some(now),
            outdated_actor: true,
            replace_immediately,
        };
        assert!(!make_candidate(false).due(&state, now, now));
        assert!(make_candidate(true).due(&state, now, now));
    }
}
