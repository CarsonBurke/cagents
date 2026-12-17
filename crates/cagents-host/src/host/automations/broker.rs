//! One sleeping coordinator owns schedule deadlines and bounded precheck
//! observations. Provider execution stays in the shared execution service.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, Weak},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use rustix::fs as rfs;
use uuid::Uuid;

use super::{
    notification_event, notifications,
    precheck::worker::{
        LaunchError, Request, Status, Worker, is_retirement_staging_name, open_precheck_census,
        reclaim_retirement_staging,
    },
    schedule::Compiled,
    service,
};
use crate::{
    automations::{Firing, FiringState, SessionMode, Trigger},
    host::{
        agent_execution,
        model::{AutomationsChanged, Claimed, SlotRetry},
        state::{HostLock, SharedHost},
    },
};

#[derive(Default)]
struct WakeState {
    generation: u64,
    stopped: bool,
    history_retry: Option<Instant>,
}

#[derive(Default)]
struct Wake {
    state: Mutex<WakeState>,
    changed: Condvar,
}

impl Wake {
    fn notify(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.generation = state.generation.wrapping_add(1);
        self.changed.notify_all();
    }
    fn wait(&self, observed: u64, timeout: Option<Duration>) -> bool {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let state = match timeout {
            Some(timeout) => {
                self.changed
                    .wait_timeout_while(state, timeout, |s| !s.stopped && s.generation == observed)
                    .unwrap_or_else(|p| p.into_inner())
                    .0
            }
            None => self
                .changed
                .wait_while(state, |s| !s.stopped && s.generation == observed)
                .unwrap_or_else(|p| p.into_inner()),
        };
        !state.stopped
    }
}

struct Inner {
    host: Weak<HostLock>,
    registry: agent_execution::SharedRegistry,
    root: PathBuf,
    wake: Wake,
    workers: Mutex<BTreeMap<Uuid, Worker>>,
    // A manual claim becomes durable before its precheck owner can be
    // published. Only this daemon's exact in-flight launches defer recovery.
    launching: Mutex<BTreeSet<Uuid>>,
    // One lazy startup census catches receipts left after a committed result
    // followed by daemon loss. Each wake visits at most 32 entries.
    cleanup: Mutex<Option<rfs::Dir>>,
    // Only transactionally pending source edges are transferred. Original
    // journal receipts stay owned until exact source acknowledgement succeeds.
    attention: Mutex<AttentionTransfer>,
    // The independent no-run lifecycle transfer owns its original receipt.
    notifications: Mutex<notifications::Transfer>,
    // When each firing waiting for an agent slot next asks for it on the
    // timer. The firing is the durable part: a daemon that restarts finds it
    // and starts afresh.
    slots: Mutex<BTreeMap<Uuid, SlotBackoff>>,
    // The idle agents whose provider couldn't be stopped when they outlived
    // their reuse time, already reported, so each is reported once.
    unretired: Mutex<BTreeSet<crate::model::AgentId>>,
}

/// When a firing refused for the agent concurrency limit asks again without
/// being told a slot is free. A run that ends wakes the scheduler, which
/// then starts the firing at once; this timer is for what frees a slot
/// without a wake, such as a raised limit. Its delay doubles with each
/// refusal, so a long wait costs few transactions.
#[derive(Clone, Copy)]
struct SlotBackoff {
    refusals: u32,
    retry: Instant,
    failed: bool,
}

impl SlotBackoff {
    const FIRST: Duration = Duration::from_secs(2);
    const LONGEST: Duration = Duration::from_secs(60);

    fn refused(previous: Option<Self>, now: Instant) -> Self {
        let refusals = previous.map_or(1, |backoff| backoff.refusals.saturating_add(1));
        Self {
            refusals,
            retry: now + Self::delay(refusals),
            failed: false,
        }
    }

    fn delay(refusals: u32) -> Duration {
        Self::FIRST
            .saturating_mul(1 << refusals.saturating_sub(1).min(16))
            .min(Self::LONGEST)
    }
}

#[derive(Clone)]
pub(in crate::host) struct Handle(Arc<Inner>);

struct PendingLaunch<'a> {
    inner: &'a Inner,
    firing: Uuid,
}

impl Drop for PendingLaunch<'_> {
    fn drop(&mut self) {
        self.inner
            .launching
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.firing);
    }
}

pub(in crate::host) struct Broker {
    handle: Handle,
    thread: Option<JoinHandle<()>>,
    /// Tells windows when automations change, for as long as this broker runs.
    _notices: Option<super::changes::Notices>,
}

/// How often the scheduler rechecks while it holds an active firing or a
/// precheck worker, whose retries no other event announces.
const OWNED_WORK_RECHECK: Duration = Duration::from_secs(60);

fn warn_slot_retry(firing: Uuid, error: &str) {
    let diagnostic: String = error
        .chars()
        .flat_map(char::escape_default)
        .take(512)
        .collect();
    tracing::warn!(%firing, error = %diagnostic, "cannot start an automation firing that waits for an agent slot");
}

fn warn_history_maintenance(error: &str) {
    let diagnostic: String = error
        .chars()
        .flat_map(char::escape_default)
        .take(512)
        .collect();
    tracing::warn!(error = %diagnostic, "automation history maintenance is temporarily unavailable");
}

impl Broker {
    pub(super) fn start(host: &SharedHost, root: PathBuf) -> Result<Self, String> {
        let cleanup = open_precheck_census(&root).map_err(|error| error.to_string())?;
        let registry = agent_execution::registry(host)?;
        let database = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .path()
            .to_owned();
        let changed = AutomationsChanged::for_database(&database);
        let notices = super::changes::Notices::start(Arc::downgrade(host), changed, database)
            .inspect_err(|error| {
                tracing::warn!(%error, "windows will not see automations change until they are read again");
            })
            .ok();
        // Registry admission already succeeded. Optional history housekeeping
        // must not prevent durable delivery or normal coordinator startup.
        let now = service::now()?;
        if let Err(error) = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .maintain_automation_history(now)
        {
            warn_history_maintenance(&error);
        }
        let handle = Handle(Arc::new(Inner {
            host: Arc::downgrade(host),
            registry,
            root,
            wake: Wake::default(),
            workers: Mutex::new(BTreeMap::new()),
            launching: Mutex::default(),
            cleanup: Mutex::new(Some(cleanup)),
            attention: Mutex::default(),
            notifications: Mutex::default(),
            slots: Mutex::default(),
            unretired: Mutex::default(),
        }));
        let owner = handle.clone();
        let thread = std::thread::Builder::new()
            .name("automation-scheduler".into())
            .spawn(move || owner.run())
            .map_err(|e| e.to_string())?;
        Ok(Self {
            handle,
            thread: Some(thread),
            _notices: notices,
        })
    }
    pub(super) fn handle(&self) -> Handle {
        self.handle.clone()
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.handle
            .0
            .wake
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .stopped = true;
        self.handle.0.wake.changed.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // Dedicated precheck owners retain their deadline after daemon exit;
        // dropping a controller is not evidence that shell descendants ended.
    }
}

impl Handle {
    pub(super) fn wake(&self) {
        self.0.wake.notify();
    }

    /// Called by the management dispatcher while it holds shared control admission.
    pub(super) fn cancel(&self, id: Uuid, firing: Uuid) -> Result<(), String> {
        let host = self.0.host.upgrade().ok_or("The daemon is stopping")?;
        let detail = {
            let registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
            let automation = registry.automation(id)?;
            let detail = registry.automation_run_detail(firing)?;
            if automation.active_firing != Some(firing) || detail.firing.automation != id {
                return Err("This firing no longer owns the automation".into());
            }
            detail
        };
        let result = if let Some(run) = detail.run {
            agent_execution::cancel_agent_run_under_control(&host, &run)
        } else {
            self.0
                .registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .cancel_unstarted_automation_firing(id, firing, service::now()?)
                .map(|_| ())
        };
        self.wake();
        result
    }

    pub(super) fn run_now(
        &self,
        id: Uuid,
        revision: u64,
        request: Uuid,
        confirmed: bool,
    ) -> Result<Firing, service::Error> {
        if !confirmed {
            return Err(
                "Confirm this automation's target, account and permissions before running it"
                    .into(),
            );
        }
        if let Some(previous) = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .previous_manual_automation_firing(id, revision, request)?
        {
            return Ok(previous);
        }
        let host = self.0.host.upgrade().ok_or("The daemon is stopping")?;
        // A run started now would be a new turn a confirmed update has to
        // wait for or interrupt, as a person's new agent launch would.
        if agent_execution::mailbox::defers_for_update(&host) {
            return Err(service::Error::UpdateInProgress);
        }
        let (automation, identity) = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_for_start(id)?;
        if automation.execution_revision != revision {
            return Err("The automation changed before this run was confirmed".into());
        }
        if automation.definition.when.is_event() {
            return Err(
                "This automation runs when an agent asks for permission, not by hand".into(),
            );
        }
        service::validate_target(&host, &automation.definition, &identity)?;
        agent_execution::selected_account(&automation.definition.agent)?;
        self.retire_expired_reuse(&host, Some(id));
        let (claim, launching) = self.claim_manual(
            id,
            revision,
            request,
            automation.next,
            confirmed,
            service::now()?,
        )?;
        let firing = claim.firing.clone();
        let result = self.launch(&host, claim);
        drop(launching);
        self.wake();
        result?;
        self.0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_firing(firing.id)
            .map_err(Into::into)
    }

    /// Starts a run of `id`, an automation that answers permission prompts,
    /// told about `prompts` of them by `input`, after its own prompt. The
    /// caller, the prompt-answering thread, holds shared control admission.
    pub(super) fn fire_on_prompts(
        &self,
        id: Uuid,
        execution_revision: u64,
        prompts: u32,
        input: &str,
    ) -> Result<Firing, String> {
        let host = self.0.host.upgrade().ok_or("The daemon is stopping")?;
        if agent_execution::mailbox::defers_for_update(&host) {
            return Err(agent_execution::NEW_WORK_HELD.into());
        }
        // The scheduler closes an agent that outlived its reuse time when it
        // wakes; a prompt can arrive first, as after the computer sleeps.
        self.retire_expired_reuse(&host, Some(id));
        let claim = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .claim_automation(
                id,
                execution_revision,
                None,
                Trigger::PermissionPrompts {
                    request: Uuid::new_v4(),
                    prompts,
                },
                None,
                false,
                Some(input),
                service::now()?,
            )?;
        let firing = claim.firing.id;
        let result = self.launch(&host, claim);
        self.wake();
        result?;
        self.0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_firing(firing)
    }

    /// Stops the idle agents that outlived their automation's reuse time,
    /// or only `only`'s, before a run would claim one; see
    /// [`service::retire_expired_reuse`]. Returns how soon to look again.
    /// The caller holds shared control admission.
    fn retire_expired_reuse(&self, host: &SharedHost, only: Option<Uuid>) -> Option<Duration> {
        let (now, done) = match service::now().and_then(|now| {
            service::retire_expired_reuse(host, &self.0.registry, only, now).map(|done| (now, done))
        }) {
            Ok(done) => done,
            Err(error) => {
                tracing::warn!(%error, "cannot check automations' reuse times");
                return Some(OWNED_WORK_RECHECK);
            }
        };
        let mut unretired = self.0.unretired.lock().unwrap_or_else(|p| p.into_inner());
        // A full pass forgets the agents it has since stopped or let go, so
        // a later failure for one is reported again.
        if only.is_none() {
            unretired.retain(|agent| done.failed.iter().any(|(failed, _)| failed == agent));
        }
        for (agent, error) in &done.failed {
            if unretired.insert(*agent) {
                tracing::warn!(
                    %agent,
                    %error,
                    "an automation's idle agent outlived its reuse time but couldn't be stopped; it is reused until it can be"
                );
            }
        }
        // Like a schedule, a reuse time is wall-clock: look again at least
        // once a minute, so a suspend or clock change is noticed.
        [
            done.next.map(|due| {
                Duration::from_millis(due.saturating_sub(now).max(50)).min(Duration::from_secs(60))
            }),
            done.settling.then_some(Duration::from_secs(1)),
            (!done.failed.is_empty()).then_some(OWNED_WORK_RECHECK),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn claim_manual(
        &self,
        id: Uuid,
        revision: u64,
        request: Uuid,
        next: Option<crate::automations::Occurrence>,
        confirmed: bool,
        now: u64,
    ) -> Result<(Claimed, Option<PendingLaunch<'_>>), String> {
        let mut registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
        let claim = registry.claim_automation(
            id,
            revision,
            None,
            Trigger::Manual { request },
            next,
            confirmed,
            None,
            now,
        )?;
        // Publish before releasing the registry census lock. A tick that sees
        // this newly committed firing must also see its launch custody. No
        // registry or launching lock is held over validation or process I/O.
        let launching = (claim.created
            && claim.firing.state == FiringState::Prechecking
            && claim.definition.precheck.is_some())
        .then(|| {
            self.0
                .launching
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(claim.firing.id);
            PendingLaunch {
                inner: &self.0,
                firing: claim.firing.id,
            }
        });
        Ok((claim, launching))
    }

    /// Caller holds shared control admission, either the IPC dispatcher or the
    /// scheduler tick below. Never acquire it again on this thread.
    fn launch(&self, host: &SharedHost, claim: Claimed) -> Result<(), String> {
        if !claim.created || !claim.firing.state.is_active() {
            return Ok(());
        }
        if let Err(error) = crate::host::client::ensure_control_open(host) {
            let now = service::now()?;
            let mut registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
            registry.fail_automation_start(claim.firing.id, error.message, now, false)?;
            if claim.definition.precheck.is_some() {
                // This branch precedes any Worker::launch attempt or proof file.
                registry.confirm_unlaunched_automation_precheck(
                    claim.firing.id,
                    claim.firing.revision,
                    now,
                )?;
            }
            return Ok(());
        }
        // A definition that can never start pauses before its precheck runs,
        // as accepting its firing would pause it without one.
        let (directory, identity) = match claim
            .definition
            .startable()
            .and_then(|()| {
                service::validate_target(host, &claim.definition, &claim.target_identity)
            })
            .and_then(|directory| {
                agent_execution::selected_account(&claim.definition.agent).map(|_| directory)
            }) {
            Ok(directory) => directory,
            Err(error) => {
                let now = service::now()?;
                let mut registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
                registry.fail_automation_start(claim.firing.id, error, now, true)?;
                if claim.definition.precheck.is_some() {
                    // Target/account refusal happened before Worker::launch.
                    registry.confirm_unlaunched_automation_precheck(
                        claim.firing.id,
                        claim.firing.revision,
                        now,
                    )?;
                }
                return Ok(());
            }
        };
        if let Some(accepted) = claim.accepted {
            let result = agent_execution::dispatch_accepted_in_directory(host, accepted, directory);
            if result.is_err() {
                self.settle_dispatch(
                    claim.firing.id,
                    result,
                    service::now().unwrap_or(claim.firing.created_ms),
                )?;
            }
        } else if let Some(precheck) = claim.definition.precheck {
            let request = Request {
                firing: claim.firing.id,
                revision: claim.firing.revision,
                directory: claim.definition.agent.target.directory,
                target_identity: identity.raw().clone(),
                precheck,
            };
            match Worker::launch(&self.0.root, &request) {
                Ok(worker) => {
                    self.0
                        .workers
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(claim.firing.id, worker);
                }
                Err(LaunchError {
                    error,
                    nothing_created,
                }) => {
                    let mut registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
                    if error.kind() == std::io::ErrorKind::AlreadyExists {
                        // A colliding private record could belong to an earlier
                        // owner. Never overwrite its evidence or repeat a shell.
                        registry.interrupt_automation_precheck(
                            claim.firing.id,
                            format!("Cannot prove precheck ownership: {error}"),
                            service::now()?,
                        )?;
                    } else {
                        // launch returns only after successful spawn and has no
                        // fallible post-spawn operation. These errors prove no
                        // helper owns the new claim, so capacity can be released.
                        registry.fail_automation_start(
                            claim.firing.id,
                            format!("Cannot start the precheck: {error}"),
                            service::now()?,
                            false,
                        )?;
                        if nothing_created {
                            match registry.confirm_unlaunched_automation_precheck(
                                claim.firing.id,
                                claim.firing.revision,
                                service::now()?,
                            ) {
                                Ok(()) => return Ok(()),
                                Err(error) => warn_history_maintenance(&error),
                            }
                        }
                        drop(registry);
                        // Failed launch may have written partial private proof.
                        // Retain actual Worker::retire custody even if no child
                        // spawned; directory absence alone is not our ACK.
                        self.0
                            .workers
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(
                                claim.firing.id,
                                Worker::recover(
                                    &self.0.root,
                                    claim.firing.id,
                                    claim.firing.revision,
                                ),
                            );
                    }
                }
            }
        }
        Ok(())
    }

    fn run(&self) {
        self.run_with(|host| self.tick(host));
    }

    fn run_with(&self, mut tick: impl FnMut(&SharedHost) -> Result<Option<Duration>, String>) {
        loop {
            let observed = {
                let state = self.0.wake.state.lock().unwrap_or_else(|p| p.into_inner());
                if state.stopped {
                    break;
                }
                state.generation
            };
            let Some(host) = self.0.host.upgrade() else {
                break;
            };
            let delay = match crate::host::service::attempt("automation scheduling", || tick(&host))
            {
                Ok(delay) => delay,
                Err(error) => {
                    tracing::warn!(%error, "automation scheduling is temporarily unavailable");
                    Some(Duration::from_secs(5))
                }
            };
            drop(host);
            if !self.0.wake.wait(observed, delay) {
                break;
            }
        }
    }

    fn transfer_attention(&self, host: &SharedHost) -> Option<Duration> {
        // Attention custody is independent of execution admission. Never poll
        // journal receipts behind the shutdown/update control writer, which
        // may be joining this coordinator. No receiver wait crosses any gate.
        let notifications = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .notifications
            .clone();
        {
            let mut attention = self.0.attention.lock().unwrap_or_else(|p| p.into_inner());
            match attention.pump(&self.0.registry, notifications.as_ref()) {
                Ok(delay) => delay,
                Err(error) => {
                    // Storage failures are reported only when the bounded
                    // local retry is due, never once per ordinary tick.
                    tracing::warn!(%error, "automation attention is awaiting durable acknowledgement");
                    Some(attention.retry_remaining(Instant::now()))
                }
            }
        }
    }

    fn history_retry_remaining(&self) -> Option<Duration> {
        let mut state = self.0.wake.state.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        let retry = state.history_retry?;
        if retry <= now {
            state.history_retry = None;
            None
        } else {
            Some(retry.duration_since(now))
        }
    }

    fn defer_history_maintenance(&self) {
        self.0
            .wake
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .history_retry = Some(Instant::now() + Duration::from_secs(60));
    }

    fn tick(&self, host: &SharedHost) -> Result<Option<Duration>, String> {
        let attention_delay = self.transfer_attention(host);
        // Receipt polling must remain possible while shutdown owns control.
        // Neither the HostState guard nor the control gate reaches advance().
        let notification_delay = self.advance_notifications(host);
        self.tick_under_control(host).map(|scheduler_delay| {
            [attention_delay, notification_delay, scheduler_delay]
                .into_iter()
                .flatten()
                .min()
        })
    }

    fn advance_notifications(&self, host: &SharedHost) -> Option<Duration> {
        let notifications = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .notifications
            .clone();
        let notifications = notifications?;
        match self
            .0
            .notifications
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .advance(&self.0.registry, &notifications, notification_event::build)
        {
            Ok(delay) => delay,
            Err(error) => {
                tracing::warn!(%error, "automation attention transfer is temporarily unavailable");
                Some(notifications::RETRY)
            }
        }
    }

    fn tick_under_control(&self, host: &SharedHost) -> Result<Option<Duration>, String> {
        let control = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .control_gate
            .clone();
        // Final update admission must exclude claims and receipt acceptance,
        // not just the eventual process spawn. Never wait behind shutdown's
        // writer: it may be joining this coordinator while dropping Broker.
        let Some(_control) = control.try_shared() else {
            return Ok(Some(Duration::from_millis(250)));
        };
        // A confirmed update's drain lets firings already claimed finish,
        // since the update waits for their prechecks and runs, but claims
        // no new one (below). Only its launch fence stops them all.
        if crate::host::client::ensure_control_open(host).is_err()
            || agent_execution::mailbox::refuses_for_update(host)
        {
            // The updater takes the launch fence before draining control
            // admission. Leave scheduled claims, slot retries and precheck
            // receipts pending until it releases that fence.
            return Ok(Some(Duration::from_millis(250)));
        }
        let now = service::now()?;
        // Optional history maintenance never gates the real work below: a
        // failure is logged and retried after a finite backoff.
        if self.history_retry_remaining().is_none() {
            let mut registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
            let maintained = registry
                .next_removed_automation_history_deadline()
                .and_then(|deadline| match deadline {
                    Some(deadline) if deadline <= now => {
                        registry.maintain_removed_automation_history(now)
                    }
                    _ => Ok(()),
                });
            drop(registry);
            if let Err(error) = maintained {
                self.defer_history_maintenance();
                warn_history_maintenance(&error);
            }
        }
        let active = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .active_automation_firings()?;
        let owners: std::collections::BTreeSet<_> = active.iter().map(|firing| firing.id).collect();
        // Broker-owned work retries some steps on the ordinary cadence, such
        // as releasing a run whose provider is still busy or retiring a
        // precheck whose child has not been reaped, and nothing else wakes
        // the scheduler for those. While any is held, keep that cadence.
        let mut owns_work = !active.is_empty();
        let mut checking = false;
        let candidates = self
            .0
            .workers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .filter(|id| !owners.contains(id))
            .copied()
            .collect::<Vec<_>>();
        for id in candidates {
            let revision = self
                .0
                .workers
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&id)
                .map(Worker::revision);
            let Some(revision) = revision else {
                continue;
            };
            self.maintain_precheck_retirement(id, revision);
        }
        checking |= self.sweep_prechecks()?;
        for firing in active {
            if let Some(run) = firing.run {
                let reconciled = self
                    .0
                    .registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .reconcile_automation_run(run, now)?;
                if let Some(firing) = reconciled.filter(|firing| firing.release_pending) {
                    checking |= self.release_run(host, &firing, now)?;
                }
            } else if matches!(
                firing.state,
                FiringState::Prechecking | FiringState::Interrupted
            ) {
                checking |= self.observe_precheck(host, &firing, now)?;
            }
        }
        // A firing waiting for an agent slot, or one newly due, would start
        // a new turn. While a confirmed update drains, both stay pending,
        // durably, for whichever daemon serves next; recheck until it ends.
        if agent_execution::mailbox::defers_for_update(host) {
            return Ok(Some(Duration::from_millis(250)));
        }
        // Before this wake's claims, so a run due now starts a new
        // conversation rather than one that outlived its reuse time.
        let reuse_delay = self.retire_expired_reuse(host, None);
        // Before this wake's claims, so a freed slot goes to the firing that
        // has waited for it rather than to a later occurrence.
        let mut slot_delay = self.retry_slots(host, now)?;
        // Four jobs per wake keeps a burst of slow filesystem validation from
        // starving completion/cleanup handling. Remaining due rows wake again.
        let due = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .due_automations(now, 4)?;
        for automation in due {
            let Some(previous) = &automation.next else {
                continue;
            };
            let Some(schedule) = automation.definition.when.schedule() else {
                continue;
            };
            let plan = Compiled::new(schedule)?.due(previous, now)?;
            if let Some(occurrence) = plan.fire {
                let expected = if plan.missed && occurrence.due_ms > previous.due_ms {
                    self.0
                        .registry
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .skip_automation_deadlines(
                            automation.id,
                            automation.execution_revision,
                            previous,
                            occurrence.clone(),
                            now,
                        )?;
                    &occurrence
                } else {
                    previous
                };
                let claim = self
                    .0
                    .registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .claim_automation(
                        automation.id,
                        automation.execution_revision,
                        Some(expected),
                        Trigger::Scheduled {
                            occurrence: occurrence.clone(),
                        },
                        Some(plan.next),
                        false,
                        None,
                        now,
                    )?;
                checking |= claim.created
                    && claim.firing.state == FiringState::Prechecking
                    && claim.definition.precheck.is_some();
                if claim.created && claim.firing.awaits_agent_slot() {
                    // Refused just now: the next wake starts its timer.
                    slot_delay = Some(
                        slot_delay
                            .map_or(SlotBackoff::FIRST, |delay| delay.min(SlotBackoff::FIRST)),
                    );
                }
                self.launch(host, claim)?;
            } else {
                self.0
                    .registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .skip_automation_deadlines(
                        automation.id,
                        automation.execution_revision,
                        previous,
                        plan.next,
                        now,
                    )?;
            }
        }
        let (automation_deadline, history_deadline) = {
            let registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
            (
                registry.next_automation_deadline()?,
                registry.next_removed_automation_history_deadline(),
            )
        };
        // A real calendar schedule is rechecked at least once a minute, so a
        // wall-clock change or a suspend is noticed. With nothing scheduled
        // there is no clock wake at all.
        let automation_delay = automation_deadline.map(|due| {
            Duration::from_millis(due.saturating_sub(now).max(50)).min(Duration::from_secs(60))
        });
        let history_delay = match history_deadline {
            Ok(None) => None,
            Ok(Some(deadline)) if deadline > now => {
                Some(Duration::from_millis((deadline - now).max(50)))
            }
            // Due: wait out a failed attempt's backoff, or continue a
            // bounded batch that left eligible history behind.
            Ok(Some(_)) => Some(
                self.history_retry_remaining()
                    .unwrap_or(Duration::from_millis(50)),
            ),
            // A failure already backing off was reported when it began.
            Err(error) => self.history_retry_remaining().or_else(|| {
                self.defer_history_maintenance();
                warn_history_maintenance(&error);
                self.history_retry_remaining()
            }),
        };
        owns_work |= !self
            .0
            .workers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty();
        let owned_delay = owns_work.then_some(OWNED_WORK_RECHECK);
        let delay = [
            automation_delay,
            history_delay,
            owned_delay,
            slot_delay,
            reuse_delay,
        ]
        .into_iter()
        .flatten()
        .min();
        let delay = if checking {
            Some(delay.map_or(Duration::from_millis(250), |delay| {
                delay.min(Duration::from_millis(250))
            }))
        } else {
            delay
        };
        drop(_control);
        // Reconciliation above may have committed a new source edge. Transfer
        // it before sleeping, outside the execution-admission guard as well.
        let attention_delay = self.transfer_attention(host);
        Ok([attention_delay, delay].into_iter().flatten().min())
    }

    /// Starts the firings waiting for an agent slot that can now have one,
    /// oldest first, and ends those that are no longer their automation's to
    /// start. Every wake asks whether a slot is free, which only reads; a
    /// firing asks for its slot regardless when its timer comes due. Returns
    /// how long until the next timer.
    fn retry_slots(&self, host: &SharedHost, now: u64) -> Result<Option<Duration>, String> {
        let waiting: Vec<_> = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .active_automation_firings()?
            .into_iter()
            .filter(|firing| firing.awaits_agent_slot())
            .collect();
        // Only this thread schedules retries, so its map is not held over
        // the registry or a launch.
        let previous = std::mem::take(&mut *self.0.slots.lock().unwrap_or_else(|p| p.into_inner()));
        let mut slots = BTreeMap::new();
        for firing in waiting {
            let backoff = previous.get(&firing.id).copied();
            let timed = backoff.is_none_or(|backoff| backoff.retry <= Instant::now());
            // Capacity wakes bypass capacity backoff. A failed retry must
            // wait for its timer so a free slot cannot cause a warning loop.
            let backing_off_error = backoff.is_some_and(|backoff| backoff.failed && !timed);
            match self.retry_slot(host, &firing, timed, !backing_off_error, now) {
                Ok(true) => {
                    let backoff = backoff
                        .filter(|_| !timed)
                        .unwrap_or_else(|| SlotBackoff::refused(backoff, Instant::now()));
                    slots.insert(firing.id, backoff);
                }
                Ok(false) => {}
                Err(_) if backing_off_error => {
                    slots.extend(backoff.map(|backoff| (firing.id, backoff)));
                }
                Err(error) => {
                    warn_slot_retry(firing.id, &error);
                    let mut backoff = SlotBackoff::refused(backoff, Instant::now());
                    backoff.failed = true;
                    slots.insert(firing.id, backoff);
                }
            }
        }
        let instant = Instant::now();
        let next = slots
            .values()
            .map(|backoff| backoff.retry.saturating_duration_since(instant))
            .min();
        *self.0.slots.lock().unwrap_or_else(|p| p.into_inner()) = slots;
        Ok(next)
    }

    /// Whether the firing still waits. It asks for its slot when one is free
    /// or it has nothing to wait for any more, and whenever `timed` says its
    /// timer came due.
    fn retry_slot(
        &self,
        host: &SharedHost,
        firing: &Firing,
        timed: bool,
        check_capacity: bool,
        now: u64,
    ) -> Result<bool, String> {
        let retry = {
            let mut registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
            if !timed && !registry.automation_slot_retry_due(firing.id, check_capacity)? {
                return Ok(true);
            }
            registry.retry_automation_slot(firing.id, now)?
        };
        match retry {
            SlotRetry::Started(accepted) => {
                self.dispatch(host, firing, *accepted, now)?;
                Ok(false)
            }
            SlotRetry::Waiting => Ok(true),
            SlotRetry::Settled => Ok(false),
        }
    }

    /// Launches a run accepted some time after its firing was claimed, once
    /// its target is confirmed to be the one that was saved.
    fn dispatch(
        &self,
        host: &SharedHost,
        firing: &Firing,
        accepted: crate::agent_execution::Accepted,
        now: u64,
    ) -> Result<(), String> {
        let (automation, identity) = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_for_start(firing.automation)?;
        match service::validate_target(host, &automation.definition, &identity) {
            Ok((directory, _)) => self.settle_dispatch(
                firing.id,
                agent_execution::dispatch_accepted_in_directory(host, accepted, directory),
                now,
            ),
            Err(error) => self
                .0
                .registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .fail_automation_start(firing.id, error, now, true),
        }
    }

    fn settle_dispatch(
        &self,
        firing: Uuid,
        result: Result<(), String>,
        now: u64,
    ) -> Result<(), String> {
        result.or_else(|error| {
            // The registry only settles runs with no launch claim. Once
            // claimed, the execution service owns the run and its outcome.
            self.0
                .registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .fail_automation_start(firing, error.clone(), now, false)
                .or(Err(error))
        })
    }

    fn release_run(&self, host: &SharedHost, firing: &Firing, now: u64) -> Result<bool, String> {
        use agent_execution::AutomationRelease;
        let detail = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_run_detail(firing.id)?;
        let run = detail
            .run
            .ok_or("The automation lost its accepted run identity")?;
        let agent = detail
            .agent
            .ok_or("The automation lost its agent identity")?;
        if !agent.closed
            && let Err(error) = agent_execution::registry(host).and_then(|store| {
                agent_execution::publish_automation_pane(host, &store, agent.id, run.id)
            })
        {
            // The initial presentation edge is independent of dispatch. Retry
            // it while this finished firing still owns its exact agent.
            tracing::warn!(run = %run.id, %error, "cannot show the automation's conversation yet");
            return Ok(false);
        }
        let release = match detail.definition.session_mode {
            SessionMode::Reuse => AutomationRelease::Reuse,
            SessionMode::Fresh => AutomationRelease::Fresh,
        };
        // Explicit user close is valid cleanup evidence even when the earlier
        // provider outcome was interrupted. It must never authorize a resend.
        let disposition = if agent.closed {
            Ok(agent_execution::Reconciliation::Closed)
        } else {
            agent_execution::reconcile_agent_run_under_control(host, &run, release)
        };
        let mut registry = self.0.registry.lock().unwrap_or_else(|p| p.into_inner());
        let result = match disposition {
            // User work in the former run pane may still be running on the
            // same provider. The exact firing's result releases the schedule.
            _ if registry.automation_chat_detached(agent.id)? => {
                registry.finish_automation_release(firing.id, &agent, now)
            }
            Ok(agent_execution::Reconciliation::Closed) => {
                let current = registry.agent(agent.id)?;
                if !current.closed {
                    Err("The provider close has no durable ownership receipt".into())
                } else {
                    registry.finish_automation_release(firing.id, &current, now)
                }
            }
            Ok(agent_execution::Reconciliation::Idle) => {
                let current = registry.agent(agent.id)?;
                registry.finish_automation_release(firing.id, &current, now)
            }
            Ok(agent_execution::Reconciliation::AwaitingConsoleOutput) => return Ok(true),
            Ok(agent_execution::Reconciliation::Busy) => {
                // No cleanup receipt yet. Keep both the exact owner and the
                // existing schedule; later deadlines skip overlap normally.
                // Retry on the ordinary scheduler cadence without replaying
                // this run or undoing an explicit disable.
                return Ok(false);
            }
            Ok(agent_execution::Reconciliation::UserOwned) => {
                registry.block_automation_release(
                    firing.id,
                    "Interactive work now owns this agent. Close it before scheduling more runs."
                        .into(),
                    now,
                )?;
                return Ok(false);
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => {
                drop(registry);
                agent_execution::announce(host, &self.0.registry);
                Ok(false)
            }
            // A durable result can arrive just before the actor drains its last
            // output and becomes idle. Keep the slot while allowing that brief
            // settling period, then surface a bounded cleanup failure.
            Err(_)
                if run.state != crate::agent_execution::State::Interrupted
                    && run
                        .finished_ms
                        .is_some_and(|finished| now >= finished && now - finished < 5_000) =>
            {
                Ok(true)
            }
            Err(error) => {
                registry.block_automation_release(
                    firing.id,
                    format!("The run ended, but its session could not be released: {error}"),
                    now,
                )?;
                Ok(false)
            }
        }
    }

    fn observe_precheck(
        &self,
        host: &SharedHost,
        firing: &Firing,
        now: u64,
    ) -> Result<bool, String> {
        if self
            .0
            .launching
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&firing.id)
        {
            return Ok(true);
        }
        let status = {
            let mut workers = self.0.workers.lock().unwrap_or_else(|p| p.into_inner());
            workers
                .entry(firing.id)
                .or_insert_with(|| Worker::recover(&self.0.root, firing.id, firing.revision))
                .status()
        };
        match status {
            Ok(Status::Running) => {
                let automation = self.0.registry.lock().unwrap_or_else(|p| p.into_inner()).automation(firing.automation)?;
                if (firing.cancel_requested || automation.execution_revision != firing.revision || (!automation.enabled && firing.trigger.follows_enabled()))
                    && let Some(worker) = self.0.workers.lock().unwrap_or_else(|p| p.into_inner()).get(&firing.id) { worker.cancel().map_err(|e| e.to_string())?; }
                return Ok(true);
            }
            Ok(Status::Complete(outcome)) => {
                let accepted = self.0.registry.lock().unwrap_or_else(|p| p.into_inner()).finish_automation_precheck(firing.id, outcome, now)?;
                if let Some(accepted) = accepted {
                    self.dispatch(host, firing, accepted, now)?;
                }
            }
            Ok(Status::CleanupUnconfirmed) | Err(_) if firing.state == FiringState::Interrupted => {}
            Ok(Status::CleanupUnconfirmed) => self.0.registry.lock().unwrap_or_else(|p| p.into_inner()).interrupt_automation_precheck(firing.id, "The precheck owner ended without a cleanup receipt; its effects and descendants are uncertain".into(), now)?,
            Err(error) => self.0.registry.lock().unwrap_or_else(|p| p.into_inner()).interrupt_automation_precheck(firing.id, format!("Cannot verify precheck cleanup: {error}"), now)?,
        }
        Ok(false)
    }

    fn maintain_precheck_retirement(&self, id: Uuid, revision: u64) {
        if let Err(error) = self.retire_precheck(id, revision) {
            // Keep custody when verification is unavailable. Other firings
            // can proceed without relying on this receipt or issuing an ACK.
            tracing::warn!(%id, %error, "precheck retirement could not be verified");
        }
    }

    fn retire_precheck(&self, id: Uuid, revision: u64) -> Result<(), String> {
        // Neither an absent active-census entry nor a missing proof directory
        // authorizes retirement. Distinguish the exact durable model states.
        let state = self
            .0
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_precheck_retirement(id, revision)?;
        if state.is_protected() {
            return Ok(());
        }
        let mut workers = self.0.workers.lock().unwrap_or_else(|p| p.into_inner());
        let directory_missing = match self.0.root.join(id.to_string()).symlink_metadata() {
            Ok(_) => false,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => return Err(error.to_string()),
        };
        if !workers.contains_key(&id)
            && directory_missing
            && Worker::retirement_revision(&self.0.root, id)
                .map_err(|error| error.to_string())?
                .is_none()
        {
            // A census can contain both names, or a cached directory entry already
            // removed by the first pass. Absence skips work; it proves no ACK.
            return Ok(());
        }
        let worker = workers
            .entry(id)
            .or_insert_with(|| Worker::recover(&self.0.root, id, revision));
        if worker.revision() != revision {
            return Err("Precheck retirement does not match its mapped worker".into());
        }
        if state.is_missing()
            && !worker.retirement_is_unlinked()
            && Worker::retirement_revision(&self.0.root, id).map_err(|error| error.to_string())?
                != Some(revision)
        {
            return Err("Missing firing has no exact durable retirement receipt".into());
        }
        match worker.retire() {
            Ok(false) => return Ok(()),
            Err(error) => {
                tracing::warn!(%id, %error, "retired precheck files could not be reclaimed");
                // Proofs (or their durable retirement receipt) remain on disk.
                // Keep live Child custody, but avoid retaining and rescanning
                // every inaccessible historical directory on ordinary ticks.
                if worker.reaped().unwrap_or(false) {
                    workers.remove(&id);
                }
                return Ok(());
            }
            Ok(true) => {}
        }
        // The actual mapped Child is reaped, and a durable exact receipt now
        // survives both directory deletion and ACK-triggered compaction.
        drop(workers);
        if state.needs_ack() {
            let acknowledged = self
                .0
                .registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .confirm_retired_automation_precheck(id, revision, service::now()?);
            if let Err(error) = acknowledged {
                // The mapped worker still owns this receipt. Retry its ACK
                // on the normal retirement cadence while scheduling other work.
                tracing::warn!(%id, %error, "precheck retirement could not be acknowledged");
                return Ok(());
            }
        }
        let mut workers = self.0.workers.lock().unwrap_or_else(|p| p.into_inner());
        let worker = workers
            .get_mut(&id)
            .ok_or("Precheck retirement lost its mapped owner")?;
        if worker.revision() != revision {
            return Err("Precheck retirement does not match its mapped worker".into());
        }
        if let Err(error) = worker.forget_retirement() {
            // Only receipt reclamation remains. Keep the mapped worker so
            // another tick can retry, including an unlink whose fsync failed.
            tracing::warn!(%id, %error, "retired precheck receipt could not be reclaimed");
            return Ok(());
        }
        workers.remove(&id);
        Ok(())
    }

    fn sweep_prechecks(&self) -> Result<bool, String> {
        let (directory, entries, more) = {
            let mut scan = self.0.cleanup.lock().unwrap_or_else(|p| p.into_inner());
            let Some(iterator) = scan.as_mut() else {
                return Ok(false);
            };
            let directory = iterator
                .fd()
                .and_then(|fd| rustix::io::fcntl_dupfd_cloexec(fd, 0))
                .map_err(|error| error.to_string())?;
            let entries = iterator
                .by_ref()
                .filter(|result| {
                    !result
                        .as_ref()
                        .is_ok_and(|entry| matches!(entry.file_name().to_bytes(), b"." | b".."))
                })
                .take(32)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?;
            let more = entries.len() == 32;
            if !more {
                *scan = None;
            }
            (directory, entries, more)
        };
        for entry in entries {
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            if is_retirement_staging_name(name) {
                let _workers = self.0.workers.lock().unwrap_or_else(|p| p.into_inner());
                if let Err(error) =
                    reclaim_retirement_staging(&directory, entry.file_name(), entry.ino())
                    && error.kind() != std::io::ErrorKind::NotFound
                {
                    tracing::warn!(%name, %error, "precheck retirement staging file could not be reclaimed");
                }
                continue;
            }
            let (id, revision) = if let Some(id) = name
                .strip_suffix(".retired")
                .and_then(|name| Uuid::parse_str(name).ok())
            {
                let revision = match Worker::retirement_revision(&self.0.root, id) {
                    Ok(Some(revision)) => revision,
                    Ok(None) => continue,
                    Err(error) => {
                        tracing::warn!(%id, %error, "precheck retirement receipt could not be verified");
                        continue;
                    }
                };
                (id, revision)
            } else {
                let Some(id) = Uuid::parse_str(name).ok() else {
                    continue;
                };
                let kind = match entry.file_type() {
                    rfs::FileType::Unknown => rfs::statat(
                        &directory,
                        entry.file_name(),
                        rfs::AtFlags::SYMLINK_NOFOLLOW,
                    )
                    .map_or(rfs::FileType::Unknown, |stat| {
                        rfs::FileType::from_raw_mode(stat.st_mode)
                    }),
                    kind => kind,
                };
                if kind != rfs::FileType::Directory {
                    continue;
                }
                let Some(revision) = self
                    .0
                    .registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .retired_automation_precheck(id)?
                else {
                    continue;
                };
                (id, revision)
            };
            self.maintain_precheck_retirement(id, revision);
        }
        Ok(more)
    }
}

// Bound both receipt ownership and work per scheduler wake. The durable source
// query has the same maximum; an unavailable journal cannot grow daemon memory.
const MAX_ATTENTION_IN_FLIGHT: usize = 100;

enum AttentionCommit {
    Waiting(std::sync::mpsc::Receiver<Result<(), String>>),
    Committed,
}

#[derive(Default)]
struct AttentionTransfer {
    in_flight: BTreeMap<crate::host::model::AutomationAttentionReceipt, AttentionCommit>,
    retry_at: Option<Instant>,
    retry_delay: Duration,
}

enum AttentionProgress {
    Idle,
    Waiting,
    Retry,
}

impl AttentionTransfer {
    fn defer_retry(&mut self, now: Instant) -> Duration {
        self.retry_delay = if self.retry_delay.is_zero() {
            Duration::from_secs(1)
        } else {
            self.retry_delay
                .saturating_mul(2)
                .min(Duration::from_secs(30))
        };
        self.retry_at = Some(now + self.retry_delay);
        self.retry_delay
    }

    fn retry_remaining(&self, now: Instant) -> Duration {
        self.retry_at
            .map(|deadline| deadline.saturating_duration_since(now))
            .unwrap_or(Duration::from_secs(1))
    }

    /// No journal wait occurs here. Queue admission is bounded, and receipts
    /// are polled before taking the registry lock. A committed receipt survives
    /// a source-ACK storage failure so the next wake can retry that ACK alone.
    fn pump(
        &mut self,
        registry: &agent_execution::SharedRegistry,
        notifications: Option<&crate::host::notifications::Handle>,
    ) -> Result<Option<Duration>, String> {
        self.pump_with_clock(registry, notifications, Instant::now)
    }

    fn pump_with_clock(
        &mut self,
        registry: &agent_execution::SharedRegistry,
        notifications: Option<&crate::host::notifications::Handle>,
        now: impl Fn() -> Instant,
    ) -> Result<Option<Duration>, String> {
        if self.retry_at.is_some_and(|deadline| deadline > now()) {
            // A send/storage cooldown never stops observing original receipt
            // completion. Defer database retries, not ownership bookkeeping.
            self.poll_receipts(registry, false)?;
            let delay = self.retry_remaining(now());
            return Ok(Some(
                if self
                    .in_flight
                    .values()
                    .any(|state| matches!(state, AttentionCommit::Waiting(_)))
                {
                    delay.min(Duration::from_millis(250))
                } else {
                    delay
                },
            ));
        }
        self.retry_at = None;
        match self.pump_ready(registry, notifications) {
            Ok(AttentionProgress::Retry) => Ok(Some(self.defer_retry(now()))),
            Ok(AttentionProgress::Idle) => {
                self.retry_delay = Duration::ZERO;
                Ok(None)
            }
            // Queue admission and pending receipts do not prove recovery.
            // Preserve prior failures until the durable handoff is idle.
            Ok(AttentionProgress::Waiting) => Ok(Some(Duration::from_millis(250))),
            Err(error) => {
                self.defer_retry(now());
                Err(error)
            }
        }
    }

    fn poll_receipts(
        &mut self,
        registry: &agent_execution::SharedRegistry,
        acknowledge: bool,
    ) -> Result<bool, String> {
        use std::sync::mpsc::TryRecvError;

        let mut retry = false;
        let receipts = self.in_flight.keys().copied().collect::<Vec<_>>();
        for receipt in receipts {
            let state = self.in_flight.get_mut(&receipt).expect("captured receipt");
            match state {
                AttentionCommit::Waiting(receiver) => match receiver.try_recv() {
                    Ok(Ok(())) => *state = AttentionCommit::Committed,
                    Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                        // The journal did not prove commit. The source row is
                        // still durable; retry only that pending evidence.
                        self.in_flight.remove(&receipt);
                        retry = true;
                        continue;
                    }
                    Err(TryRecvError::Empty) => continue,
                },
                AttentionCommit::Committed => {}
            }
        }
        if acknowledge {
            let committed = self
                .in_flight
                .iter()
                .filter_map(|(receipt, state)| {
                    matches!(state, AttentionCommit::Committed).then_some(*receipt)
                })
                .collect::<Vec<_>>();
            if !committed.is_empty() {
                registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .ack_automation_attention_batch(&committed)?;
                // Retire proof only after the whole transaction commits. Any
                // failure retains every Committed entry for ACK-only retry.
                // An exact stale ACK can never remove a replacement edge.
                for receipt in committed {
                    self.in_flight.remove(&receipt);
                }
            }
        }

        Ok(retry)
    }

    fn pump_ready(
        &mut self,
        registry: &agent_execution::SharedRegistry,
        notifications: Option<&crate::host::notifications::Handle>,
    ) -> Result<AttentionProgress, String> {
        if self.poll_receipts(registry, true)? {
            return Ok(AttentionProgress::Retry);
        }
        // The first page may consist entirely of these original in-flight
        // edges. At capacity do not acquire a source write transaction merely
        // to rediscover them. Keep the full page limit below when partially
        // occupied, so an in-flight prefix cannot starve later source rows.
        if self.in_flight.len() == MAX_ATTENTION_IN_FLIGHT {
            return Ok(AttentionProgress::Waiting);
        }
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        // Nothing owed: a read settles an idle tick without waiting on another
        // connection's write lock while this registry mutex is held. A row
        // committed just after this read is the same as one after the transaction.
        if self.in_flight.is_empty() && !registry.has_pending_automation_attention()? {
            return Ok(AttentionProgress::Idle);
        }
        // A short Immediate source transaction also excludes writers using a
        // separate execution connection. A stale loaded edge must not enqueue
        // after its committed replacement. Handle admission is only a bounded
        // queue operation; no journal/receiver wait runs inside this callback.
        registry.with_pending_automation_attention(MAX_ATTENTION_IN_FLIGHT, |pending| {
            let busy = !pending.is_empty() || !self.in_flight.is_empty();
            if !busy {
                return Ok(AttentionProgress::Idle);
            }
            let Some(notifications) = notifications else {
                return Ok(AttentionProgress::Retry);
            };
            for pending in pending {
                if self.in_flight.contains_key(&pending.receipt) {
                    continue;
                }
                if self.in_flight.len() == MAX_ATTENTION_IN_FLIGHT {
                    break;
                }
                match notifications.record_committed(pending.event) {
                    Ok(receiver) => {
                        self.in_flight
                            .insert(pending.receipt, AttentionCommit::Waiting(receiver));
                    }
                    // Full/stopped queues leave the source untouched. Do not
                    // make backpressure fail an unrelated scheduling tick.
                    Err(_) => return Ok(AttentionProgress::Retry),
                }
            }
            Ok(AttentionProgress::Waiting)
        })
    }
}

#[cfg(test)]
mod attention_tests;

#[cfg(test)]
mod slot_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::state::HostState;

    fn manual_precheck_fixture() -> (
        tempfile::TempDir,
        SharedHost,
        Handle,
        crate::automations::Automation,
    ) {
        use crate::{host::model::Registry, model::ProjectKind, workspace_model::ModelEdit};

        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: "/fixture".into(),
                name: "Fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let definition = serde_json::from_value(serde_json::json!({
            "name":"Manual check", "prompt":"Fixture prompt",
            "agent":{"provider":"Claude","account":null,"target":{"repository":"/fixture","directory":"/fixture","channel":null},"surface":"Chat","model":null,"permission_mode":null},
            "schedule":{"pattern":{"daily":{"hour":9,"minute":0}},"timezone":"UTC"},
            "session_mode":"fresh","precheck":{"command":"exit 0","timeout_seconds":1}
        })).unwrap();
        let automation = registry
            .create_automation(
                definition,
                100,
                crate::automations::DirectoryIdentity {
                    device: 1,
                    inode: 1,
                },
            )
            .unwrap();
        let host = crate::host::service::test_host();
        let handle = Handle(Arc::new(Inner {
            host: Arc::downgrade(&host),
            registry: Arc::new(Mutex::new(registry)),
            root: directory.path().join("prechecks"),
            wake: Wake::default(),
            workers: Mutex::default(),
            launching: Mutex::default(),
            cleanup: Mutex::new(None),
            attention: Mutex::default(),
            notifications: Mutex::default(),
            slots: Mutex::default(),
            unretired: Mutex::default(),
        }));
        (directory, host, handle, automation)
    }

    #[test]
    fn staging_census_waits_for_publication_to_release_workers() {
        use std::os::unix::fs::OpenOptionsExt;

        let (_directory, _host, handle, _) = manual_precheck_fixture();
        let root = &handle.0.root;
        crate::secure_file::prepare_private_directory(root).unwrap();
        let firing = Uuid::new_v4();
        let stage = root.join(format!(".{firing}.retired-{}", Uuid::new_v4()));
        let receipt = root.join(format!("{firing}.retired"));
        let publisher = handle.0.workers.lock().unwrap();
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&stage)
            .unwrap();
        *handle.0.cleanup.lock().unwrap() = Some(open_precheck_census(root).unwrap());

        std::thread::scope(|scope| {
            let (finished, done) = std::sync::mpsc::channel();
            let handle = &handle;
            let sweep = scope.spawn(move || {
                assert!(!handle.sweep_prechecks().unwrap());
                finished.send(()).unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while handle.0.cleanup.lock().unwrap().is_some() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let enumerated = handle.0.cleanup.lock().unwrap().is_none();
            let waited = done.recv_timeout(Duration::from_millis(100))
                == Err(std::sync::mpsc::RecvTimeoutError::Timeout);
            let published = std::fs::rename(&stage, &receipt);
            drop(publisher);
            sweep.join().unwrap();
            assert!(enumerated, "the census never reached the staging entry");
            assert!(
                waited,
                "the census completed while the publisher held the lock"
            );
            published.unwrap();
        });
        assert!(receipt.is_file());
    }

    fn overdue_daily_schedule(
        definition: &mut crate::automations::Definition,
        now: u64,
    ) -> crate::automations::Occurrence {
        let minute = (now / 60_000 + 12 * 60) % (24 * 60);
        definition.when.schedule_mut().unwrap().pattern =
            crate::automations::SchedulePattern::Daily {
                hour: (minute / 60).try_into().unwrap(),
                minute: (minute % 60).try_into().unwrap(),
            };
        let previous = Compiled::new(definition.when.schedule().unwrap())
            .unwrap()
            .next_after(now - 24 * 60 * 60 * 1000)
            .unwrap();
        assert!(previous.due_ms < now);
        previous
    }

    #[test]
    fn manual_precheck_claim_defers_only_its_own_recovery_until_worker_publication() {
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};

        let (_directory, host, handle, automation) = manual_precheck_fixture();
        let request = Uuid::new_v4();
        let (claim, launching) = handle
            .claim_manual(automation.id, 1, request, None, true, 200)
            .unwrap();
        assert!(launching.is_some());
        // A concurrent retry reads the same durable receipt but must not take
        // away the original launch's custody when its own scope ends.
        let (retried, retry_launching) = handle
            .claim_manual(automation.id, 1, request, None, true, 201)
            .unwrap();
        assert!(!retried.created);
        assert_eq!(retried.firing.id, claim.firing.id);
        assert!(retry_launching.is_none());
        drop(retry_launching);

        // This other committed firing has no in-process launch custodian,
        // exactly as after restart. Its absent receipt must remain uncertain.
        let recovered = {
            let mut registry = handle.0.registry.lock().unwrap();
            let other = registry
                .create_automation(
                    automation.definition.clone(),
                    100,
                    automation.target_identity,
                )
                .unwrap();
            registry
                .claim_automation(
                    other.id,
                    1,
                    None,
                    Trigger::Manual {
                        request: Uuid::new_v4(),
                    },
                    None,
                    true,
                    None,
                    200,
                )
                .unwrap()
                .firing
        };
        let observer = handle.clone();
        let observed_host = host.clone();
        let pending_id = claim.firing.id;
        let recovered_id = recovered.id;
        std::thread::spawn(move || {
            // Obtain the actual committed active census, as tick does; do not
            // inject a fabricated firing into the observation under test.
            let active = observer
                .0
                .registry
                .lock()
                .unwrap()
                .active_automation_firings()
                .unwrap();
            assert_eq!(active.len(), 2);
            for firing in active {
                assert_eq!(
                    observer
                        .observe_precheck(&observed_host, &firing, 300)
                        .unwrap(),
                    firing.id == pending_id
                );
            }
        })
        .join()
        .unwrap();
        {
            let registry = handle.0.registry.lock().unwrap();
            assert_eq!(
                registry.automation_firing(pending_id).unwrap().state,
                FiringState::Prechecking
            );
            assert_eq!(
                registry.automation_firing(recovered_id).unwrap().state,
                FiringState::Interrupted
            );
            assert!(
                registry
                    .automation(automation.id)
                    .unwrap()
                    .blocked
                    .is_none()
            );
        }
        assert!(!handle.0.workers.lock().unwrap().contains_key(&pending_id));

        // Publish a real lease-backed owner record, without launching a shell
        // or provider. Publication precedes releasing the launch guard, just
        // as Worker::launch followed by workers.insert does in production.
        crate::secure_file::prepare_private_directory(&handle.0.root).unwrap();
        let owner_directory = handle.0.root.join(pending_id.to_string());
        crate::secure_file::prepare_private_directory(&owner_directory).unwrap();
        let lease = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(owner_directory.join("lease"))
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        handle.0.workers.lock().unwrap().insert(
            pending_id,
            Worker::recover(&handle.0.root, pending_id, claim.firing.revision),
        );
        drop(launching);
        assert!(handle.observe_precheck(&host, &claim.firing, 400).unwrap());
        assert_eq!(
            handle
                .0
                .registry
                .lock()
                .unwrap()
                .automation_firing(pending_id)
                .unwrap()
                .state,
            FiringState::Prechecking
        );
        // Once ownership really disappears without a receipt, normal recovery
        // must still record uncertainty rather than inventing success.
        drop(lease);
        assert!(!handle.observe_precheck(&host, &claim.firing, 500).unwrap());
        assert_eq!(
            handle
                .0
                .registry
                .lock()
                .unwrap()
                .automation_firing(pending_id)
                .unwrap()
                .state,
            FiringState::Interrupted
        );
    }

    #[test]
    fn a_definition_that_can_no_longer_start_pauses_before_its_precheck() {
        let (_directory, host, handle, automation) = manual_precheck_fixture();
        let enabled = handle
            .0
            .registry
            .lock()
            .unwrap()
            .set_automation_enabled(
                automation.id,
                automation.revision,
                Some(crate::automations::Occurrence {
                    due_ms: 60_000,
                    local: "1970-01-01T00:01".into(),
                }),
                true,
                100,
            )
            .unwrap();
        let (mut claim, launching) = handle
            .claim_manual(
                automation.id,
                enabled.execution_revision,
                Uuid::new_v4(),
                None,
                true,
                200,
            )
            .unwrap();
        assert_eq!(claim.firing.state, FiringState::Prechecking);
        // As read back from a definition saved before each provider's
        // permission modes were checked; the fixture's target never exists,
        // so this is refused first or not at all.
        claim.definition.agent.permission_mode = Some("never".into());
        let firing = claim.firing.id;
        handle.launch(&host, claim).unwrap();
        drop(launching);
        let registry = handle.0.registry.lock().unwrap();
        let firing = registry.automation_firing(firing).unwrap();
        assert_eq!(firing.state, FiringState::Failed);
        assert!(
            firing
                .diagnostic
                .as_deref()
                .unwrap()
                .starts_with("Claude Code has no permission mode \"never\"")
        );
        assert!(!handle.0.workers.lock().unwrap().contains_key(&firing.id));
        let automation = registry.automation(automation.id).unwrap();
        assert!(!automation.enabled);
        assert!(automation.next.is_none());
    }

    #[test]
    fn an_unremovable_retired_precheck_receipt_does_not_block_due_work() {
        retired_precheck_receipt_does_not_block_due_work(true);
    }

    #[test]
    fn an_unverifiable_retired_precheck_receipt_does_not_block_due_work() {
        retired_precheck_receipt_does_not_block_due_work(false);
    }

    fn retired_precheck_receipt_does_not_block_due_work(block_unlink: bool) {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        let (_directory, host, handle, automation) = manual_precheck_fixture();
        let now = service::now().unwrap();
        let mut definition = automation.definition;
        let previous = overdue_daily_schedule(&mut definition, now);
        {
            let mut registry = handle.0.registry.lock().unwrap();
            let (_, identity) = registry.automation_for_start(automation.id).unwrap();
            let automation = registry
                .edit_automation(
                    automation.id,
                    automation.revision,
                    definition,
                    now,
                    identity,
                )
                .unwrap();
            registry
                .set_automation_enabled(
                    automation.id,
                    automation.revision,
                    Some(previous.clone()),
                    true,
                    now,
                )
                .unwrap();
        }

        // The firing row has already been pruned after its durable cleanup
        // ACK. Its exact on-disk retirement receipt is all that remains.
        let root = &handle.0.root;
        std::fs::DirBuilder::new().mode(0o700).create(root).unwrap();
        let firing = Uuid::new_v4();
        let receipt = root.join(format!("{firing}.retired"));
        let bytes = serde_json::to_vec(&serde_json::json!({
            "version": 1, "firing": firing, "revision": 1, "device": 2, "inode": 3
        }))
        .unwrap();
        std::fs::write(&receipt, &bytes).unwrap();
        if block_unlink {
            std::fs::set_permissions(&receipt, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o500)).unwrap();
        } else {
            // The receipt is present, but opening it as a private proof must fail.
            std::fs::set_permissions(&receipt, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        handle
            .0
            .workers
            .lock()
            .unwrap()
            .insert(firing, Worker::recover(root, firing, 1));
        let tick = handle.tick(&host);
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&receipt, std::fs::Permissions::from_mode(0o600)).unwrap();
        tick.expect("receipt collection must not block other automations");
        assert_eq!(std::fs::read(&receipt).unwrap(), bytes);
        let next = handle
            .0
            .registry
            .lock()
            .unwrap()
            .automation(automation.id)
            .unwrap()
            .next
            .unwrap();
        assert!(next.due_ms > now, "overdue schedule did not advance");
        handle.tick(&host).unwrap();
        assert!(
            !receipt.exists(),
            "the next tick should reclaim the receipt"
        );
    }

    #[test]
    fn a_failed_precheck_retirement_ack_does_not_block_due_work() {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

        for startup in [false, true] {
            let (_directory, host, handle, original) = manual_precheck_fixture();
            let now = service::now().unwrap();
            let (firing, due) = {
                let mut registry = handle.0.registry.lock().unwrap();
                let firing = registry
                    .claim_automation(
                        original.id,
                        original.execution_revision,
                        None,
                        Trigger::Manual {
                            request: Uuid::new_v4(),
                        },
                        None,
                        true,
                        None,
                        now,
                    )
                    .unwrap()
                    .firing;
                registry
                    .finish_automation_precheck(
                        firing.id,
                        super::super::precheck::Outcome::Stopped {
                            state: FiringState::Skipped,
                            skip: Some(crate::automations::SkipReason::PrecheckExit),
                            diagnostic: "fixture precheck completed".into(),
                        },
                        now,
                    )
                    .unwrap();
                let mut definition = original.definition;
                let previous = overdue_daily_schedule(&mut definition, now);
                let due = registry
                    .create_automation(definition, now, original.target_identity)
                    .unwrap();
                registry
                    .set_automation_enabled(due.id, due.revision, Some(previous), true, now)
                    .unwrap();
                registry
                    .set_automation_history_ack_failure_for_test(true)
                    .unwrap();
                (firing, due.id)
            };

            let root = &handle.0.root;
            std::fs::DirBuilder::new().mode(0o700).create(root).unwrap();
            let receipt = root.join(format!("{}.retired", firing.id));
            serde_json::to_writer(
                std::fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&receipt)
                    .unwrap(),
                &serde_json::json!({
                    "version": 1,
                    "firing": firing.id,
                    "revision": firing.revision,
                    "device": 2,
                    "inode": 3,
                }),
            )
            .unwrap();
            if startup {
                *handle.0.cleanup.lock().unwrap() = Some(open_precheck_census(root).unwrap());
            } else {
                handle
                    .0
                    .workers
                    .lock()
                    .unwrap()
                    .insert(firing.id, Worker::recover(root, firing.id, firing.revision));
            }

            handle
                .tick(&host)
                .expect("retirement ACK must not gate scheduling");
            assert!(receipt.exists(), "failed ACK must retain exact custody");
            {
                let registry = handle.0.registry.lock().unwrap();
                let next = registry.automation(due).unwrap().next.unwrap();
                assert!(
                    next.due_ms > now,
                    "unrelated overdue schedule did not advance"
                );
                registry
                    .set_automation_history_ack_failure_for_test(false)
                    .unwrap();
            }
            handle.tick(&host).unwrap();
            assert!(!receipt.exists(), "a successful ACK allows retirement");
        }
    }

    #[test]
    fn failed_or_panicked_manual_launch_does_not_hide_missing_cleanup_forever() {
        for panic in [false, true] {
            let (_directory, host, handle, automation) = manual_precheck_fixture();
            let attempted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let (_claim, _launching) = handle
                    .claim_manual(automation.id, 1, Uuid::new_v4(), None, true, 200)
                    .unwrap();
                if panic {
                    panic!("launch interrupted before owner publication");
                }
                Err::<(), _>("launch failed before owner publication")
            }));
            if panic {
                assert!(attempted.is_err());
            } else {
                assert!(attempted.unwrap().is_err());
            }
            let active = handle
                .0
                .registry
                .lock()
                .unwrap()
                .active_automation_firings()
                .unwrap();
            assert_eq!(active.len(), 1);
            assert!(!handle.observe_precheck(&host, &active[0], 300).unwrap());
            let registry = handle.0.registry.lock().unwrap();
            let interrupted = registry.automation_firing(active[0].id).unwrap();
            assert_eq!(interrupted.state, FiringState::Interrupted);
            assert_eq!(
                registry.automation(automation.id).unwrap().active_firing,
                Some(interrupted.id)
            );
            assert!(
                registry
                    .automation(automation.id)
                    .unwrap()
                    .blocked
                    .is_some()
            );
            assert!(interrupted.run.is_none());
        }
    }

    #[test]
    fn proposal_inspection_does_not_wake_scheduler_but_a_new_decline_does() {
        use crate::{
            agent::Provider,
            agent_execution::{Authority, Lineage, Origin, Spec, Surface, Target},
            automations::{
                Definition, DirectoryIdentity, ProposalState, ProposalSummary, Request, Response,
                Schedule, SchedulePattern,
            },
            host::model::Registry,
            model::{ProjectKind, TerminalId},
            workspace_model::ModelEdit,
        };
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path().to_path_buf();
        let foreign_repository = directory.path().join("other-project");
        let mut model = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        for path in [&repository, &foreign_repository] {
            model
                .apply(&ModelEdit::OpenProject {
                    repository: path.clone(),
                    name: "Read wake fixture".into(),
                    kind: ProjectKind::Folder,
                })
                .unwrap();
        }
        let host = crate::host::service::test_host();
        host.lock().unwrap().install_model(model);
        let registry = agent_execution::registry(&host).unwrap();
        // No coordinator thread, worker, provider, or timer is started. Inspect
        // the actual wake generation the scheduler's Condvar observes.
        let handle = Handle(Arc::new(Inner {
            host: Arc::downgrade(&host),
            registry: registry.clone(),
            root: directory.path().into(),
            wake: Wake::default(),
            workers: Mutex::default(),
            launching: Mutex::default(),
            cleanup: Mutex::new(None),
            attention: Mutex::default(),
            notifications: Mutex::default(),
            slots: Mutex::default(),
            unretired: Mutex::default(),
        }));
        host.lock().unwrap().automations = Some(handle.clone());
        let control = host.lock().unwrap().control_gate.clone();
        let _admission = control.shared();
        let without_wake = |request: Request| {
            let before = handle.0.wake.state.lock().unwrap().generation;
            let description = format!("{request:?}");
            let result = service::process_under_control(&host, Authority::default(), request);
            assert_eq!(
                handle.0.wake.state.lock().unwrap().generation,
                before,
                "read-only request woke the scheduler: {description}"
            );
            result
        };
        assert_eq!(
            without_wake(Request::PendingProposals {
                repository: repository.clone(),
                after: None,
                limit: 1,
            })
            .unwrap(),
            Response::Proposals(Vec::new())
        );
        let owner = Origin::Child {
            parent: Lineage(TerminalId::new()),
        };
        let mut proposals = Vec::new();
        for (id, path) in [(1, &repository), (2, &repository), (3, &foreign_repository)] {
            let definition = Definition {
                name: format!("Read fixture {id}"),
                prompt: "A saved fixture, never dispatched".into(),
                agent: Spec {
                    provider: Provider::Claude,
                    account: None,
                    target: Target {
                        repository: path.clone(),
                        directory: path.clone(),
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: None,
                    reasoning_effort: None,
                    permission_mode: None,
                },
                when: crate::automations::When::Schedule(Schedule {
                    pattern: SchedulePattern::Hourly { minute: 0 },
                    timezone: "UTC".into(),
                }),
                builtin: None,
                visibility: None,
                session_mode: SessionMode::Fresh,
                reuse_minutes: None,
                precheck: None,
            };
            proposals.push(
                registry
                    .lock()
                    .unwrap()
                    .propose_automation(
                        Uuid::from_u128(id),
                        owner.clone(),
                        definition.clone(),
                        definition,
                        DirectoryIdentity {
                            device: 1,
                            inode: id as u64,
                        },
                        None,
                        100,
                    )
                    .unwrap(),
            );
        }
        let before_model = registry.lock().unwrap().model().unwrap();
        assert_eq!(
            without_wake(Request::PendingProposals {
                repository: repository.clone(),
                after: None,
                limit: 1,
            })
            .unwrap(),
            Response::Proposals(vec![ProposalSummary::from(&proposals[0])])
        );
        assert_eq!(
            without_wake(Request::PendingProposals {
                repository: repository.clone(),
                after: Some(proposals[0].id),
                limit: 100,
            })
            .unwrap(),
            Response::Proposals(vec![ProposalSummary::from(&proposals[1])])
        );
        assert_eq!(
            without_wake(Request::PendingProposals {
                repository: foreign_repository,
                after: None,
                limit: 100,
            })
            .unwrap(),
            Response::Proposals(vec![ProposalSummary::from(&proposals[2])])
        );
        assert_eq!(
            without_wake(Request::Proposal {
                id: proposals[0].id
            })
            .unwrap(),
            Response::Proposal(Box::new(proposals[0].clone()))
        );
        let error = without_wake(Request::Proposal {
            id: Uuid::from_u128(4),
        })
        .unwrap_err();
        let service::Error::Invalid(message) = error else {
            panic!("a missing proposal must remain an invalid request: {error}");
        };
        assert_eq!(message, "The automation proposal is unavailable");
        {
            let registry = registry.lock().unwrap();
            assert_eq!(registry.model().unwrap(), before_model);
            for proposal in &proposals {
                assert_eq!(
                    registry
                        .automation_proposal(proposal.id, None)
                        .unwrap()
                        .as_ref(),
                    Some(proposal)
                );
            }
            assert!(registry.automations(None, 100).unwrap().is_empty());
        }
        // Windows watching notifications are told the project's pending
        // requests changed, so they need not poll for them.
        let (watching, unwatched) = {
            let mut host = host.lock().unwrap();
            let watching = host.register_client(1);
            let unwatched = host.register_client(2);
            host.watch_notifications(
                1,
                crate::notifications::Presence {
                    window: "primary".into(),
                    application: Default::default(),
                    focused_target: None,
                    sessions: Vec::new(),
                    focused: None,
                },
            );
            (watching, unwatched)
        };
        // Everything sent so far, without waiting for more.
        let told = |delivery: &crate::host::delivery::DeliveryQueue| {
            delivery.close_after_drain();
            std::iter::from_fn(|| delivery.pop())
                .filter_map(|envelope| match envelope.into_message() {
                    crate::terminal_ipc::ServerMessage::AutomationProposalsChanged {
                        repository,
                    } => Some(repository),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let before = handle.0.wake.state.lock().unwrap().generation;
        let decision = Request::ResolveProposal {
            id: proposals[0].id,
            revision: proposals[0].revision,
            approved: false,
        };
        let mut declined = proposals[0].clone();
        declined.state = ProposalState::Declined;
        assert_eq!(
            service::process_under_control(&host, Authority::default(), decision.clone()).unwrap(),
            Response::Proposal(Box::new(declined.clone()))
        );
        assert_eq!(
            handle.0.wake.state.lock().unwrap().generation,
            before.wrapping_add(1),
            "a newly committed decision must still wake scheduling"
        );
        assert_eq!(told(&watching), std::slice::from_ref(&repository));
        assert!(told(&unwatched).is_empty());
        assert_eq!(
            registry
                .lock()
                .unwrap()
                .automation_proposal(declined.id, None)
                .unwrap(),
            Some(declined.clone())
        );
        assert_eq!(
            without_wake(Request::Proposal { id: declined.id }).unwrap(),
            Response::Proposal(Box::new(declined.clone()))
        );
        assert_eq!(
            without_wake(decision).unwrap(),
            Response::Proposal(Box::new(declined)),
            "terminal decision replay does not commit another change"
        );
        assert_eq!(
            without_wake(Request::PendingProposals {
                repository,
                after: None,
                limit: 100
            })
            .unwrap(),
            Response::Proposals(vec![ProposalSummary::from(&proposals[1])])
        );
        assert!(
            registry
                .lock()
                .unwrap()
                .automations(None, 100)
                .unwrap()
                .is_empty(),
            "inspection and decline never create a schedule"
        );
        assert!(handle.0.workers.lock().unwrap().is_empty());
    }

    #[test]
    fn busy_cleanup_preserves_schedule_and_never_reenables_explicit_pause() {
        use crate::{
            agent_execution::{Destination, State, Update},
            automations::{Definition, Schedule, SchedulePattern, SkipReason},
            host::agent_execution::{
                self,
                tests::{fixture, isolated},
            },
        };
        if isolated("host::automations::broker::tests::busy_cleanup_preserves_schedule_and_never_reenables_explicit_pause").is_some() {
            return;
        }
        let (host, request, path) = fixture();
        let Destination::New(spec) = request.destination else {
            unreachable!()
        };
        let registry = agent_execution::registry(&host).unwrap();
        let handle = Handle(Arc::new(Inner {
            host: Arc::downgrade(&host),
            registry: registry.clone(),
            root: path.parent().unwrap().join("prechecks"),
            wake: Wake::default(),
            workers: Mutex::default(),
            launching: Mutex::default(),
            cleanup: Mutex::new(None),
            attention: Mutex::default(),
            notifications: Mutex::default(),
            slots: Mutex::default(),
            unretired: Mutex::default(),
        }));
        // Exercise both retire-on-idle and retain-for-reuse policies. Each uses
        // a real offline native actor held busy beyond the cleanup grace.
        for mode in [SessionMode::Fresh, SessionMode::Reuse] {
            for pause in [false, true] {
                let root = path.parent().unwrap();
                let _ = std::fs::remove_file(root.join("cleanup-release"));
                let _ = std::fs::remove_file(root.join("cleanup-busy"));
                let automation = service::create(
                    &host,
                    Definition {
                        name: "Busy cleanup fixture".into(),
                        prompt: "HOLD_CLEANUP_BUSY".into(),
                        agent: spec.clone(),
                        when: crate::automations::When::Schedule(Schedule {
                            pattern: SchedulePattern::Hourly { minute: 0 },
                            timezone: "UTC".into(),
                        }),
                        builtin: None,
                        visibility: None,
                        session_mode: mode,
                        reuse_minutes: None,
                        precheck: None,
                    },
                )
                .unwrap();
                let due = crate::automations::Occurrence {
                    due_ms: 300,
                    local: "fixture".into(),
                };
                let enabled = registry
                    .lock()
                    .unwrap()
                    .set_automation_enabled(
                        automation.id,
                        automation.revision,
                        Some(due.clone()),
                        true,
                        100,
                    )
                    .unwrap();
                let claim = registry
                    .lock()
                    .unwrap()
                    .claim_automation(
                        enabled.id,
                        enabled.execution_revision,
                        None,
                        Trigger::Manual {
                            request: Uuid::new_v4(),
                        },
                        None,
                        true,
                        None,
                        200,
                    )
                    .unwrap();
                let accepted = claim.accepted.unwrap();
                agent_execution::dispatch_accepted(&host, accepted.clone()).unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while !root.join("cleanup-busy").exists() {
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(10));
                }
                // A terminal execution result does not prove its native actor
                // is idle. Keep that distinction explicit at the model seam.
                let current = registry.lock().unwrap().agent_run(accepted.run.id).unwrap();
                registry
                    .lock()
                    .unwrap()
                    .update_agent_run(
                        current.id,
                        current.revision,
                        Update::Finished {
                            state: State::Failed,
                            result: Default::default(),
                        },
                        210,
                    )
                    .unwrap();
                let firing = registry
                    .lock()
                    .unwrap()
                    .reconcile_automation_run(current.id, 220)
                    .unwrap()
                    .unwrap();
                let prompts = std::fs::read_to_string(root.join("prompts")).unwrap();
                assert!(!handle.release_run(&host, &firing, 10_000).unwrap());
                let retained = registry.lock().unwrap().automation(automation.id).unwrap();
                assert!(retained.enabled);
                assert_eq!(retained.next, Some(due.clone()));
                assert_eq!(retained.active_firing, Some(firing.id));
                assert!(retained.blocked.is_none());
                let next = crate::automations::Occurrence {
                    due_ms: 400,
                    local: "next".into(),
                };
                let overlap = registry
                    .lock()
                    .unwrap()
                    .claim_automation(
                        enabled.id,
                        enabled.execution_revision,
                        Some(&due),
                        Trigger::Scheduled {
                            occurrence: due.clone(),
                        },
                        Some(next.clone()),
                        false,
                        None,
                        300,
                    )
                    .unwrap();
                assert_eq!(overlap.firing.skip, Some(SkipReason::Overlap));
                assert!(overlap.accepted.is_none());
                if pause {
                    registry
                        .lock()
                        .unwrap()
                        .set_automation_enabled(enabled.id, enabled.revision, None, false, 310)
                        .unwrap();
                    assert!(!handle.release_run(&host, &firing, 10_001).unwrap());
                    assert!(
                        !registry
                            .lock()
                            .unwrap()
                            .automation(enabled.id)
                            .unwrap()
                            .enabled
                    );
                }
                std::fs::write(root.join("cleanup-release"), "release").unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                loop {
                    handle.release_run(&host, &firing, 10_002).unwrap();
                    let observed = registry.lock().unwrap().automation(enabled.id).unwrap();
                    assert!(
                        pause || observed.enabled,
                        "cleanup unexpectedly paused {mode:?}: {observed:?}"
                    );
                    if registry
                        .lock()
                        .unwrap()
                        .automation(enabled.id)
                        .unwrap()
                        .active_firing
                        .is_none()
                    {
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "idle actor did not release"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                let finished = registry.lock().unwrap().automation(enabled.id).unwrap();
                assert_eq!(finished.enabled, !pause);
                assert_eq!(finished.next, if pause { None } else { Some(next) });
                let history = registry
                    .lock()
                    .unwrap()
                    .automation_firing(firing.id)
                    .unwrap();
                assert_eq!(history.state, FiringState::Failed);
                assert!(!history.release_pending);
                assert_eq!(
                    std::fs::read_to_string(root.join("prompts")).unwrap(),
                    prompts
                );
                if !pause {
                    let next = finished.next.as_ref().unwrap();
                    let resumed = registry
                        .lock()
                        .unwrap()
                        .claim_automation(
                            finished.id,
                            finished.execution_revision,
                            Some(next),
                            Trigger::Scheduled {
                                occurrence: next.clone(),
                            },
                            Some(crate::automations::Occurrence {
                                due_ms: 500,
                                local: "later".into(),
                            }),
                            false,
                            None,
                            400,
                        )
                        .unwrap()
                        .accepted
                        .expect("future schedule should remain runnable");
                    assert_eq!(
                        resumed.agent.id == accepted.agent.id,
                        mode == SessionMode::Reuse
                    );
                    agent_execution::dispatch_accepted(&host, resumed.clone()).unwrap();
                    let deadline = std::time::Instant::now() + Duration::from_secs(10);
                    loop {
                        let run = registry.lock().unwrap().agent_run(resumed.run.id).unwrap();
                        if run.state.is_terminal() {
                            assert_eq!(run.state, State::Succeeded);
                            break;
                        }
                        assert!(std::time::Instant::now() < deadline);
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    assert_eq!(
                        std::fs::read_to_string(root.join("prompts")).unwrap(),
                        format!("{prompts}prompt\n")
                    );
                    let latest = registry
                        .lock()
                        .unwrap()
                        .latest_agent_run(resumed.agent.id)
                        .unwrap();
                    agent_execution::reconcile_agent_run(&host, &latest, true).unwrap();
                }
                if mode == SessionMode::Reuse {
                    let latest = registry
                        .lock()
                        .unwrap()
                        .latest_agent_run(accepted.agent.id)
                        .unwrap();
                    agent_execution::reconcile_agent_run(&host, &latest, true).unwrap();
                } else {
                    // Releasing a fresh run stopped its provider and kept the
                    // conversation in its workspace as history (#7600).
                    let registry = registry.lock().unwrap();
                    assert!(!registry.agent(accepted.agent.id).unwrap().closed);
                    assert!(registry.agent_process_ended(accepted.agent.id).unwrap());
                }
            }
        }
    }

    #[test]
    fn scheduler_retries_a_panicked_tick_and_stops() {
        let directory = tempfile::tempdir().unwrap();
        let host = crate::host::service::test_host();
        let handle = Handle(Arc::new(Inner {
            host: Arc::downgrade(&host),
            registry: Arc::new(Mutex::new(
                crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
            )),
            root: directory.path().into(),
            wake: Wake::default(),
            workers: Mutex::default(),
            launching: Mutex::default(),
            cleanup: Mutex::new(None),
            attention: Mutex::default(),
            notifications: Mutex::default(),
            slots: Mutex::default(),
            unretired: Mutex::default(),
        }));
        let (reported, received) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let mut ticks = 0;
            handle.run_with(|host| {
                ticks += 1;
                if ticks == 1 {
                    handle.0.wake.notify();
                    let _guard = host.lock().unwrap();
                    let _reentrant = host.lock().unwrap();
                    unreachable!();
                }
                let _guard = host.lock().unwrap();
                handle.0.wake.state.lock().unwrap().stopped = true;
                reported.send(ticks).unwrap();
                Ok(Some(Duration::ZERO))
            });
        });
        assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap(), 2);
        thread.join().unwrap();
    }

    #[test]
    fn empty_scheduler_waits_for_an_event_instead_of_a_fixed_tick() {
        let directory = tempfile::tempdir().unwrap();
        let host = crate::host::service::test_host();
        let handle = Handle(Arc::new(Inner {
            host: Arc::downgrade(&host),
            registry: Arc::new(Mutex::new(
                crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
            )),
            root: directory.path().into(),
            wake: Wake::default(),
            workers: Mutex::default(),
            launching: Mutex::default(),
            cleanup: Mutex::new(None),
            attention: Mutex::default(),
            notifications: Mutex::default(),
            slots: Mutex::default(),
            unretired: Mutex::default(),
        }));
        let wake = handle.clone();
        let (reported, received) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let mut ticks = 0;
            handle.run_with(|_| {
                ticks += 1;
                reported.send(ticks).unwrap();
                if ticks == 2 {
                    handle.0.wake.state.lock().unwrap().stopped = true;
                }
                Ok(None)
            });
        });
        assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
        assert!(
            received.recv_timeout(Duration::from_millis(100)).is_err(),
            "an empty scheduler must not create a periodic wake"
        );
        wake.wake();
        assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap(), 2);
        thread.join().unwrap();
    }

    #[test]
    fn a_tick_with_nothing_scheduled_or_owned_sets_no_deadline() {
        use crate::{
            host::model::Registry,
            model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
        };
        let directory = tempfile::tempdir().unwrap();
        let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let host = Arc::new(crate::host::state::HostLock::new(HostState::new(
            HostSessionProof {
                host_session_id: HostSessionId::new("test"),
                boot_id: BootId::new("test"),
                host_incarnation: HostIncarnation::new("test"),
            },
        )));
        let handle = Handle(Arc::new(Inner {
            host: Arc::downgrade(&host),
            registry: Arc::new(Mutex::new(registry)),
            root: directory.path().join("prechecks"),
            wake: Wake::default(),
            workers: Mutex::default(),
            launching: Mutex::default(),
            cleanup: Mutex::new(None),
            attention: Mutex::default(),
            notifications: Mutex::default(),
            slots: Mutex::default(),
            unretired: Mutex::default(),
        }));
        assert_eq!(handle.tick(&host).unwrap(), None);
    }

    #[test]
    fn update_write_gate_defers_precheck_observation_without_blocking_scheduler_shutdown() {
        use crate::{
            host::model::Registry,
            model::{BootId, HostIncarnation, HostSessionId, HostSessionProof, ProjectKind},
            workspace_model::ModelEdit,
        };
        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: "/fixture".into(),
                name: "Fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let definition = serde_json::from_value(serde_json::json!({
            "name":"Pending check", "prompt":"Fixture prompt",
            "agent":{"provider":"Claude","account":null,"target":{"repository":"/fixture","directory":"/fixture","channel":null},"surface":"Chat","model":null,"permission_mode":null},
            "schedule":{"pattern":{"daily":{"hour":9,"minute":0}},"timezone":"UTC"},
            "session_mode":"fresh","precheck":{"command":"exit 0","timeout_seconds":1}
        })).unwrap();
        let automation = registry
            .create_automation(
                definition,
                100,
                crate::automations::DirectoryIdentity {
                    device: 1,
                    inode: 1,
                },
            )
            .unwrap();
        let claim = registry
            .claim_automation(
                automation.id,
                1,
                None,
                Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        let host = Arc::new(crate::host::state::HostLock::new(HostState::new(
            HostSessionProof {
                host_session_id: HostSessionId::new("test"),
                boot_id: BootId::new("test"),
                host_incarnation: HostIncarnation::new("test"),
            },
        )));
        let registry = Arc::new(Mutex::new(registry));
        let handle = Handle(Arc::new(Inner {
            host: Arc::downgrade(&host),
            registry: registry.clone(),
            root: directory.path().join("prechecks"),
            wake: Wake::default(),
            workers: Mutex::default(),
            launching: Mutex::default(),
            cleanup: Mutex::new(None),
            attention: Mutex::default(),
            notifications: Mutex::default(),
            slots: Mutex::default(),
            unretired: Mutex::default(),
        }));
        let gate = host.lock().unwrap().control_gate.clone();
        let exclusive = gate.exclusive();
        assert_eq!(
            handle.tick(&host).unwrap(),
            Some(Duration::from_millis(250))
        );
        assert_eq!(
            registry
                .lock()
                .unwrap()
                .automation_firing(claim.firing.id)
                .unwrap()
                .state,
            FiringState::Prechecking
        );
        drop(exclusive);
        handle.tick(&host).unwrap();
        assert_eq!(
            registry
                .lock()
                .unwrap()
                .automation_firing(claim.firing.id)
                .unwrap()
                .state,
            FiringState::Interrupted,
            "after admission releases, the missing cleanup receipt is observed honestly"
        );
    }

    #[test]
    fn automation_attention_keeps_new_edges_durable_without_backfilling_acknowledged_history() {
        use crate::{
            agent_execution::{State, Update},
            automations::DirectoryIdentity,
            host::model::Registry,
            model::ProjectKind,
            workspace_model::ModelEdit,
        };
        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: "/fixture".into(),
                name: "Fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let definition = serde_json::from_value(serde_json::json!({
            "name":"Fixture", "prompt":"Fixture prompt",
            "agent":{"provider":"Claude","account":null,"target":{"repository":"/fixture","directory":"/fixture","channel":null},"surface":"Chat","model":null,"permission_mode":null},
            "schedule":{"pattern":{"daily":{"hour":9,"minute":0}},"timezone":"UTC"},
            "session_mode":"fresh","precheck":null
        })).unwrap();
        let automation = registry
            .create_automation(
                definition,
                100,
                DirectoryIdentity {
                    device: 1,
                    inode: 1,
                },
            )
            .unwrap();
        let claim = registry
            .claim_automation(
                automation.id,
                1,
                None,
                Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        let accepted = claim.accepted.unwrap();
        assert!(
            registry
                .pending_automation_attention(100)
                .unwrap()
                .is_empty()
        );
        let run = registry
            .update_agent_run(
                accepted.run.id,
                1,
                Update::Started {
                    provider_key: "turn".into(),
                },
                300,
            )
            .unwrap();
        let run = registry
            .update_agent_run(run.id, run.revision, Update::Waiting, 400)
            .unwrap();
        let first = registry
            .pending_automation_attention(100)
            .unwrap()
            .remove(0);
        assert!(registry.ack_automation_attention(first.receipt).unwrap());
        assert!(
            registry
                .pending_automation_attention(100)
                .unwrap()
                .is_empty()
        );
        let run = registry
            .update_agent_run(run.id, run.revision, Update::Resumed, 500)
            .unwrap();
        let run = registry
            .update_agent_run(run.id, run.revision, Update::Waiting, 600)
            .unwrap();
        let second = registry
            .pending_automation_attention(100)
            .unwrap()
            .remove(0);
        assert_ne!(first.event.evidence.key, second.event.evidence.key);
        assert_eq!(first.event.target(), second.event.target());
        assert!(!registry.ack_automation_attention(first.receipt).unwrap());
        assert_eq!(
            registry.pending_automation_attention(100).unwrap()[0].receipt,
            second.receipt
        );
        registry
            .update_agent_run(
                run.id,
                run.revision,
                Update::Finished {
                    state: State::Interrupted,
                    result: Default::default(),
                },
                700,
            )
            .unwrap();
        let finished = registry
            .pending_automation_attention(100)
            .unwrap()
            .remove(0);
        assert_eq!(
            finished.event.evidence.kind,
            crate::notifications::Kind::Interrupted
        );
        assert_eq!(
            finished.event.source_session(),
            None,
            "pre-attachment evidence needs no fabricated session"
        );
        assert!(!registry.ack_automation_attention(second.receipt).unwrap());
        assert!(registry.ack_automation_attention(finished.receipt).unwrap());
        assert!(
            registry
                .pending_automation_attention(100)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn stopped_notification_journal_keeps_no_run_receipt_and_scheduler_control_progress() {
        use crate::{
            automations::DirectoryIdentity, host::model::Registry, model::ProjectKind,
            workspace_model::ModelEdit,
        };
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path().to_owned();
        let mut model = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        model
            .apply(&ModelEdit::OpenProject {
                repository: repository.clone(),
                name: "Fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let definition = serde_json::from_value(serde_json::json!({
            "name":"Private fixture", "prompt":"Private fixture prompt",
            "agent":{"provider":"Codex","account":null,"target":{"repository":repository,"directory":repository,"placement":null},"surface":"Chat","model":null,"permission_mode":null,"reasoning_effort":null},
            "schedule":{"pattern":{"daily":{"hour":9,"minute":0}},"timezone":"UTC"},
            "session_mode":"fresh","precheck":null
        })).unwrap();
        let automation = model
            .create_automation(
                definition,
                100,
                DirectoryIdentity {
                    device: 1,
                    inode: 1,
                },
            )
            .unwrap();
        model
            .set_automation_enabled(
                automation.id,
                automation.revision,
                Some(crate::automations::Occurrence {
                    due_ms: 60_000,
                    local: "fixture".into(),
                }),
                true,
                200,
            )
            .unwrap();
        model
            .apply(&ModelEdit::CloseProject { repository })
            .unwrap();
        let before = model.pending_automation_notifications(100).unwrap();
        assert_eq!(before.len(), 1);
        let host = crate::host::service::test_host();
        // This is the actual stopped-enqueue behavior, not a fake successful
        // journal receipt. No notification thread/portal/provider is started.
        let (notifications, _) = crate::host::notifications::Handle::inert_for_test();
        host.lock().unwrap().notifications = Some(notifications);
        let registry = Arc::new(Mutex::new(model));
        let handle = Handle(Arc::new(Inner {
            host: Arc::downgrade(&host),
            registry: registry.clone(),
            root: directory.path().join("prechecks"),
            wake: Wake::default(),
            workers: Mutex::default(),
            launching: Mutex::default(),
            cleanup: Mutex::new(None),
            attention: Mutex::default(),
            notifications: Mutex::default(),
            slots: Mutex::default(),
            unretired: Mutex::default(),
        }));
        let control = host.lock().unwrap().control_gate.clone();
        let exclusive = control.exclusive();
        assert_eq!(
            handle.tick(&host).unwrap(),
            Some(Duration::from_millis(250))
        );
        drop(exclusive);
        let delay = handle.tick(&host).unwrap().unwrap();
        assert!(delay > Duration::ZERO && delay <= notifications::RETRY);
        assert_eq!(
            registry
                .lock()
                .unwrap()
                .pending_automation_notifications(100)
                .unwrap(),
            before
        );
        assert!(
            registry
                .lock()
                .unwrap()
                .active_automation_firings()
                .unwrap()
                .is_empty()
        );
        assert!(
            registry
                .lock()
                .unwrap()
                .due_automations(service::now().unwrap(), 4)
                .unwrap()
                .is_empty()
        );
        assert!(handle.0.workers.lock().unwrap().is_empty());
        assert_eq!(
            handle.0.wake.state.lock().unwrap().generation,
            0,
            "journal progress uses the existing finite wait, not read-triggered wakes"
        );
        assert!(
            handle.0.attention.lock().unwrap().in_flight.is_empty(),
            "a no-run event cannot invent AgentRun attention"
        );
    }
    include!("broker/history_tests.rs");
}
