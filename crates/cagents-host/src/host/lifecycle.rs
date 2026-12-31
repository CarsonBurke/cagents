//! Deadline-driven retirement. Cleanup and receipt reads run outside HostState.
use super::model::Registry;
use super::state::{Retirement, SharedHost};
use crate::upgrade::handoff::UnattachedDisposition;
use crate::{daemon::child_reaper, model::TerminalId, terminal::TerminalRetirement};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, TryLockError},
    time::{Duration, Instant},
};

const EXITED_RETENTION: Duration = Duration::from_secs(10 * 60);
// Match the existing five-second durable-notification retry cadence. Only an
// uncertain or deferred pin census, lost native owner without a process
// to watch, or suspended child custody arms this deadline.
const RETENTION_RETRY: Duration = Duration::from_secs(5);

pub(super) struct Lifecycle {
    retention: Duration,
    retention_error_reported: bool,
    idle: IdleTimer,
    waiting: Vec<Arc<crate::daemon::PinnedProcess>>,
    settlement_retry: Option<Instant>,
    custody_retry: Option<Instant>,
}

impl Lifecycle {
    pub(super) fn new() -> Self {
        Self::for_identity(crate::instance::IS_DEVELOPMENT)
    }

    fn for_identity(development: bool) -> Self {
        Self {
            retention: duration_setting("CAGENTS_EXITED_TERMINAL_RETENTION_SECS", EXITED_RETENTION),
            retention_error_reported: false,
            idle: IdleTimer::new(
                development,
                duration_setting(
                    "CAGENTS_DEVELOPMENT_IDLE_TIMEOUT_SECS",
                    Duration::from_secs(30 * 60),
                ),
            ),
            waiting: Vec::new(),
            settlement_retry: None,
            custody_retry: None,
        }
    }

    #[cfg(test)]
    fn testing(retention: Duration) -> Self {
        Self {
            retention,
            retention_error_reported: false,
            idle: IdleTimer::new(false, Duration::ZERO),
            waiting: Vec::new(),
            settlement_retry: None,
            custody_retry: None,
        }
    }

    pub(super) fn waiting_holders(&self) -> &[Arc<crate::daemon::PinnedProcess>] {
        &self.waiting
    }

    pub(super) fn maintain(&mut self, host: &SharedHost, connected: bool) -> Option<Instant> {
        self.settlement_retry = None;
        self.settle_retirements(host);
        #[cfg(target_os = "linux")]
        self.settle_lost_native_owners(host);
        let retention = earliest(self.maintain_retention(host), self.settlement_retry);
        let deadline = earliest(retention, self.retry_suspended_custody(Instant::now()));
        let deadline = earliest(
            deadline,
            crate::device_service::image_upload::expire_idle(Instant::now()),
        );
        let deadline = earliest(
            deadline,
            crate::device_service::file_upload::expire_idle(Instant::now()),
        );
        let deadline = earliest(
            deadline,
            crate::device_service::file_download::expire_idle(Instant::now()),
        );
        let deadline = earliest(
            deadline,
            crate::device_service::editor_save::expire_idle(Instant::now()),
        );
        if !self.idle.enabled {
            return deadline;
        }
        let (candidate, gate, registry, evidence) = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            (
                state.development_idle() && !connected,
                state.control_gate.clone(),
                state.services.execution_registry(),
                state.upgrade_evidence.get(),
            )
        };
        let now = Instant::now();
        let idle = if candidate {
            // Empty ownership is checked under the existing admission writer;
            // no new launch may slip between that check and shutdown's latch.
            // Waiting for it would stop the accept loop, so look again soon
            // and keep the idle deadline.
            let Some(_admission) = gate.try_exclusive() else {
                return earliest(deadline, Some(now + RETENTION_RETRY));
            };
            let quiescent = registry.is_some_and(|registry| {
                let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
                matches!(registry.cleanup_execution_is_quiescent(), Ok(true))
                    && registry
                        .active_automation_firings()
                        .is_ok_and(|runs| runs.is_empty())
                    // Whether there is one, at whatever time.
                    && matches!(registry.next_automation_deadline(0), Ok(None))
            });
            let recovered = evidence.is_none_or(|store| {
                store.load().is_ok_and(|saved| {
                    saved.is_none_or(|saved| {
                        saved.terminals.is_empty()
                            && saved.carried.is_empty()
                            && saved.chats.is_empty()
                    })
                }) && store.unattached().is_ok_and(|rows| {
                    // A stopped entry records a restart whose teardown was
                    // proved. The separate holder census still has to pass.
                    rows.iter()
                        .all(|row| row.disposition == UnattachedDisposition::Stopped)
                })
            });
            let no_holders = quiescent && recovered && holders_empty();
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            let idle = no_holders && !connected && state.development_idle();
            if idle && self.idle.expired(now) {
                tracing::info!("Stopping an unused development daemon");
                state.stay_away();
                state.request_shutdown();
                crate::daemon::wake();
            }
            idle
        } else {
            false
        };
        let idle = self.idle.update(now, idle);
        earliest(deadline, idle)
    }

    #[cfg(target_os = "linux")]
    fn settle_lost_native_owners(&mut self, host: &SharedHost) {
        use crate::chat::native_holder::NativeExit;

        let pending = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chats
            .values()
            .filter(|record| record.handle().native_exit_pending())
            .map(|record| record.handle())
            .collect::<Vec<_>>();
        // Process inspection and completion callbacks must run outside HostState.
        for handle in pending {
            match handle.settle_lost_native_owner() {
                NativeExit::Waiting(process) | NativeExit::HolderLeft(process) => {
                    self.waiting.push(Arc::new(process))
                }
                NativeExit::Pending => {
                    self.settlement_retry
                        .get_or_insert_with(|| Instant::now() + RETENTION_RETRY);
                }
                NativeExit::Exited | NativeExit::Unobservable => {}
            }
        }
    }

    fn retry_suspended_custody(&mut self, now: Instant) -> Option<Instant> {
        if !child_reaper::has_suspended_custody() {
            self.custody_retry = None;
            return None;
        }
        if self.custody_retry.is_none_or(|deadline| now >= deadline) {
            match child_reaper::retry_preserved() {
                Ok(report) if report.rearmed > 0 => {
                    tracing::info!(
                        rearmed = report.rearmed,
                        retained = report.retained,
                        "Rearmed suspended original child custody"
                    );
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%error, "Suspended original child custody could not be rearmed");
                }
            }
            if !child_reaper::has_suspended_custody() {
                self.custody_retry = None;
                return None;
            }
            self.custody_retry = Some(now + RETENTION_RETRY);
        }
        self.custody_retry
    }

    fn settle_retirements(&mut self, host: &SharedHost) {
        self.waiting.clear();
        let (gate, registry, ready, retry) =
            observe_terminal_retirements(host, Some(&mut self.waiting), false);
        if retry {
            self.settlement_retry = Some(Instant::now() + RETENTION_RETRY);
        }
        if ready.is_empty() {
            return;
        }
        let Some(admission) = gate.try_exclusive() else {
            self.settlement_retry = Some(Instant::now() + RETENTION_RETRY);
            return;
        };
        apply_ready_retirements_exclusive(
            host,
            registry.as_ref(),
            ready,
            Some(&mut self.retention_error_reported),
            Some(&mut self.settlement_retry),
        );
        drop(admission);
    }

    fn maintain_retention(&mut self, host: &SharedHost) -> Option<Instant> {
        let now = Instant::now();
        let (deadline, gate, registry) = {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            state.observe_completed_terminals(now);
            (
                state.terminal_retention_deadline(self.retention, &BTreeSet::new()),
                state.control_gate.clone(),
                state.services.execution_registry(),
            )
        };
        let deadline = deadline?;
        if deadline > now {
            return Some(deadline);
        }
        let expired = || {
            host.lock()
                .unwrap_or_else(|p| p.into_inner())
                .expired_terminal_handles(now, self.retention, &BTreeSet::new())
                .into_iter()
                .map(|(id, _)| id)
                .collect::<BTreeSet<TerminalId>>()
        };
        // Any wake reaches here while a saved pane's expired terminal exists.
        // A writer waiting at the gate holds back every new ordinary request
        // until the slowest shared request ends. So settle pinned candidates
        // without it, and never wait for it for the rest.
        let unfenced = expired();
        if let Census::Pinned(pinned) = pin_census(registry.as_ref(), &unfenced)
            && unfenced.is_subset(&pinned)
        {
            self.retention_error_reported = false;
            return host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .terminal_retention_deadline(self.retention, &pinned);
        }
        let Some(admission) = gate.try_exclusive() else {
            return Some(Instant::now() + RETENTION_RETRY);
        };
        let pinned = match pin_census(registry.as_ref(), &expired()) {
            Census::Busy => return Some(Instant::now() + RETENTION_RETRY),
            Census::Pinned(pinned) => {
                self.retention_error_reported = false;
                pinned
            }
            Census::Failed(error) => {
                if !self.retention_error_reported {
                    tracing::warn!(%error, "Completed terminal retention is deferred; pane ownership is unknown");
                    self.retention_error_reported = true;
                }
                // No holder retirement has started, so there is no pidfd edge
                // to wake a quiet listener after the pin census recovers. Keep
                // exact ownership and retry on a real future deadline instead.
                return Some(Instant::now() + RETENTION_RETRY);
            }
        };
        let handles = {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            let handles = state.expired_terminal_handles(now, self.retention, &pinned);
            for (id, handle) in &handles {
                state
                    .terminal_retirements
                    .insert(*id, Retirement::submitting(handle.clone()));
                state.inventory_changed();
            }
            handles
        };
        drop(admission);
        // Already-reserved join service, no new cleanup thread or queue.
        for (id, handle) in handles {
            if let Err(error) = handle.begin_completed_retirement() {
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                state.terminal_retirements.mutate(&id, |entry| {
                    if entry.handle.same_worker(&handle) {
                        entry.failure = Some(error.into());
                    }
                });
            }
        }
        host.lock()
            .unwrap_or_else(|p| p.into_inner())
            .terminal_retention_deadline(self.retention, &pinned)
    }
}

type ReadyRetirement = (
    TerminalId,
    uuid::Uuid,
    crate::terminal::TerminalHandle,
    Option<Result<(), String>>,
    bool,
);

/// Reconciles failed or stale `terminal_retirements` while the caller
/// already holds `control_gate` exclusively (e.g. during shutdown or upgrade
/// admission). Pending in-flight retirements whose resident terminal is still
/// settling (`failure.is_none()` with matching worker) are left untouched.
pub(super) fn reconcile_terminal_retirements_exclusive(host: &SharedHost) {
    let (_gate, registry, ready, _retry) = observe_terminal_retirements(host, None, true);
    if ready.is_empty() {
        return;
    }
    apply_ready_retirements_exclusive(host, registry.as_ref(), ready, None, None);
}

fn observe_terminal_retirements(
    host: &SharedHost,
    mut waiting: Option<&mut Vec<Arc<crate::daemon::PinnedProcess>>>,
    failed_or_stale_only: bool,
) -> (
    Arc<super::control_gate::ControlGate>,
    Option<Arc<crate::host::model::RegistryMutex>>,
    Vec<ReadyRetirement>,
    bool,
) {
    let (gate, registry, proof, observations) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let observations = state
            .terminal_retirements
            .iter()
            .filter_map(|(id, entry)| {
                // An in-flight explicit close owns its ticket and final
                // compaction. Once it fails (`failure.is_some()`), no active
                // request owns it anymore so maintenance/upgrade can retry or
                // clear it once unreferenced.
                if entry.explicit_close && entry.failure.is_none() {
                    return None;
                }
                let source = state
                    .terminals
                    .get(id)
                    .filter(|record| record.handle.same_worker(&entry.handle))
                    .map(|record| record.session.clone());
                if failed_or_stale_only && entry.failure.is_none() && source.is_some() {
                    return None;
                }
                Some((
                    *id,
                    entry.ticket,
                    entry.handle.clone(),
                    source,
                    entry.failure.is_some(),
                ))
            })
            .collect::<Vec<_>>();
        (
            state.control_gate.clone(),
            state.services.execution_registry(),
            state.proof_handle(),
            observations,
        )
    };
    // Receipt authorization and filesystem reads must not block terminal event
    // callbacks or keep shared admission held.
    let mut ready = Vec::new();
    let mut retry = false;
    for (id, ticket, handle, source, was_failed) in observations {
        let Some(source) = source else {
            ready.push((id, ticket, handle, None, was_failed));
            continue;
        };
        let mut status = handle.completed_retirement(&source, &proof);
        if matches!(status, TerminalRetirement::Pending) && was_failed && handle.is_completed() {
            let _ = handle.begin_completed_retirement();
            status = handle.completed_retirement(&source, &proof);
            if matches!(status, TerminalRetirement::Pending) {
                retry = true;
            }
        }
        match status {
            TerminalRetirement::Pending => {}
            TerminalRetirement::WaitingForHolder(original) => {
                if let Some(waiting) = waiting.as_deref_mut() {
                    waiting.push(original);
                }
            }
            TerminalRetirement::Released => {
                ready.push((id, ticket, handle, Some(Ok(())), was_failed))
            }
            TerminalRetirement::Retained(error) => {
                ready.push((id, ticket, handle, Some(Err(error)), was_failed))
            }
        }
    }
    (gate, registry, ready, retry)
}

fn apply_ready_retirements_exclusive(
    host: &SharedHost,
    registry: Option<&Arc<crate::host::model::RegistryMutex>>,
    ready: Vec<ReadyRetirement>,
    mut retention_error_reported: Option<&mut bool>,
    mut settlement_retry: Option<&mut Option<Instant>>,
) {
    let candidates: BTreeSet<TerminalId> = ready
        .iter()
        .filter_map(|(id, _, _, result, _)| matches!(result, Some(Ok(()))).then_some(*id))
        .collect();
    // Fences normal pin publications and rechecks durable membership just
    // before removal. Unknown or newly pinned results remain listed.
    let pinned = if candidates.is_empty() {
        Some(Ok(BTreeSet::new()))
    } else {
        match pin_census(registry, &candidates) {
            Census::Busy => {
                if let Some(retry) = settlement_retry.as_deref_mut() {
                    *retry = Some(Instant::now() + RETENTION_RETRY);
                }
                None
            }
            Census::Pinned(pinned) => Some(Ok(pinned)),
            Census::Failed(error) => Some(Err(error)),
        }
    };
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    let exit_was_blocked =
        state.ordinary_exit_cleanup_pending() && state.ordinary_exit_cleanup_blocked();
    let mut dropped = Vec::new();
    let mut retired = Vec::new();
    for (id, ticket, handle, result, was_failed) in ready {
        if !state
            .terminal_retirements
            .get(&id)
            .is_some_and(|entry| entry.ticket == ticket && entry.handle.same_worker(&handle))
        {
            continue;
        }
        if !state
            .terminals
            .get(&id)
            .is_some_and(|record| record.handle.same_worker(&handle))
        {
            dropped.push(state.terminal_retirements.remove(&id));
            state.inventory_changed();
            state.retry_failed_ordinary_exit_cleanup();
            continue;
        }
        let error = match result {
            Some(Err(error)) => Some(error),
            Some(Ok(())) => {
                if state.terminal_retention_protected(id, &handle)
                    || (was_failed && state.terminal_retirement_pinned_in_state(id, &handle))
                {
                    Some(
                        "A live terminal or conversation still references this terminal; result retained"
                            .into(),
                    )
                } else {
                    match &pinned {
                        Some(Ok(pins)) if !pins.contains(&id) => None,
                        Some(Ok(_)) => Some(
                            "A saved pane claimed this terminal while cleanup settled; result retained"
                                .into(),
                        ),
                        // Uncertainty is not a failure: the released holder stays
                        // released, and the census decides on a later retry.
                        Some(Err(error)) => {
                            if let Some(reported) = retention_error_reported.as_deref_mut()
                                && !*reported
                            {
                                tracing::warn!(%error, "Terminal cleanup finished but pane ownership is unknown");
                                *reported = true;
                            }
                            if let Some(retry) = settlement_retry.as_deref_mut() {
                                *retry = Some(Instant::now() + RETENTION_RETRY);
                            }
                            continue;
                        }
                        None => continue,
                    }
                }
            }
            None => continue,
        };
        if let Some(error) = error {
            let changed = state
                .terminal_retirements
                .mutate(&id, |entry| {
                    if entry.failure.as_deref() != Some(error.as_str()) {
                        tracing::warn!(terminal = %id, %error, "Completed terminal remains listed for explicit cleanup");
                        entry.failure = Some(error);
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
            if changed {
                state.inventory_changed();
            }
        } else {
            retired.push(state.retire_terminal_if_current(id, &handle));
        }
    }
    let wake_exit = exit_was_blocked && !state.ordinary_exit_cleanup_blocked();
    drop(state);
    drop(retired);
    drop(dropped);
    if wake_exit {
        // The accept loop already checked custody before maintenance ran.
        crate::daemon::wake();
        #[cfg(all(test, target_os = "linux"))]
        super::exit_drain_tests::owner_cleanup_tests::observe_retirement_wake();
    }
}

enum Census {
    Pinned(BTreeSet<TerminalId>),
    /// Another thread holds the registry, possibly across a durable commit.
    Busy,
    Failed(String),
}

// Maintenance shares the accept loop's thread, and may hold the control gate.
// Waiting out a slow commit here would stop every new connection with it.
fn pin_census(
    registry: Option<&Arc<crate::host::model::RegistryMutex>>,
    candidates: &BTreeSet<TerminalId>,
) -> Census {
    let Some(registry) = registry else {
        return Census::Failed("The workspace registry is unavailable".to_owned());
    };
    let registry = match registry.try_lock() {
        Ok(registry) => registry,
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(TryLockError::WouldBlock) => return Census::Busy,
    };
    match registry.pinned_terminals(candidates) {
        Ok(pinned) => Census::Pinned(pinned),
        Err(error) => Census::Failed(error),
    }
}

fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn duration_setting(name: &str, fallback: Duration) -> Duration {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds <= 365 * 24 * 60 * 60)
        .map(Duration::from_secs)
        .unwrap_or(fallback)
}

struct IdleTimer {
    enabled: bool,
    timeout: Duration,
    deadline: Option<Instant>,
}
impl IdleTimer {
    fn new(enabled: bool, timeout: Duration) -> Self {
        Self {
            enabled,
            timeout,
            deadline: None,
        }
    }
    fn expired(&self, now: Instant) -> bool {
        self.deadline.is_some_and(|deadline| now >= deadline)
    }
    fn update(&mut self, now: Instant, idle: bool) -> Option<Instant> {
        if self.enabled && idle {
            self.deadline.get_or_insert(now + self.timeout);
        } else {
            self.deadline = None;
        }
        self.deadline
    }
}

fn holders_empty() -> bool {
    use crate::daemon::holder_registry::{self as registry, Kind};
    [Kind::Terminal, Kind::Native].into_iter().all(|kind| {
        registry::directory(kind)
            .is_ok_and(|directory| holder_directory_empty(&directory).unwrap_or(false))
    })
}

/// Absence observation must never repair permissions, parse away uncertainty,
/// remove a stale holder's still-live root evidence, or contact a process.
fn holder_directory_empty(directory: &std::path::Path) -> std::io::Result<bool> {
    use crate::daemon::holder_registry::is_discovery_record;
    use std::{fs, io, os::unix::fs::MetadataExt};
    crate::secure_file::reject_symlink_components(directory)?;
    let private = |metadata: &fs::Metadata| {
        metadata.is_dir()
            && !metadata.file_type().is_symlink()
            && metadata.uid() == crate::daemon::current_uid()
            && metadata.mode() & 0o077 == 0
    };
    let before = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = directory
                .parent()
                .ok_or_else(|| io::Error::other("holder directory has no parent"))?;
            return if private(&fs::symlink_metadata(parent)?) {
                Ok(true)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unsafe missing-holder directory parent",
                ))
            };
        }
        Err(error) => return Err(error),
    };
    if !private(&before) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe holder directory",
        ));
    }
    let held = crate::fs_safety::Root::open(directory)?;
    let opened = held.metadata()?;
    if !private(&opened) || (opened.dev(), opened.ino()) != (before.dev(), before.ino()) {
        return Err(io::Error::other(
            "holder directory changed during absence observation",
        ));
    }
    // Readdir is bound to the already-validated directory, even if its public
    // name is replaced while scanning. No record bytes or targets are opened.
    if crate::fs_safety::any_entry_within(&held, is_discovery_record)
        .map_err(|error| io::Error::other(error.to_string()))?
    {
        return Ok(false);
    }
    let after = fs::symlink_metadata(directory)?;
    if !private(&after) || (after.dev(), after.ino()) != (opened.dev(), opened.ino()) {
        return Err(io::Error::other(
            "holder directory changed before absence was confirmed",
        ));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        daemon::{
            HostLease, RuntimePaths,
            holder_registry::{Kind, Process, Record},
        },
        host::{
            model::Registry,
            state::{HostLock, HostState},
        },
        model::{
            HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe, TerminalContinuity,
            TerminalSession,
        },
        terminal::{TerminalConfig, TerminalHandle},
    };
    use std::{
        collections::BTreeMap,
        fs,
        io::Write,
        os::unix::fs::{MetadataExt, PermissionsExt, symlink},
        process::{Child, Command, Stdio},
        thread,
    };

    fn isolated_lifecycle_case() -> bool {
        const CHILD: &str = "CAGENTS_LIFECYCLE_REGRESSION_CHILD";
        let name = thread::current().name().unwrap().to_owned();
        if std::env::var(CHILD).as_deref() == Ok(name.as_str()) {
            return false;
        }
        use crate::{host::fixture_test, process::CommandSpec};
        let private = fixture_test::root("lc-", &std::env::temp_dir());
        let command =
            fixture_test::exact(CommandSpec::new(std::env::current_exe().unwrap()), &name)
                .env(CHILD, &name)
                .env("XDG_RUNTIME_DIR", private.path())
                .env("TMPDIR", private.path())
                .timeout(Duration::from_secs(40));
        // HOME and opaque caller authority remain inherited; only fixture paths
        // and this exact self-child selector change.
        let output = fixture_test::run_logged(&command, private.path(), "stdout.log", "stderr.log");
        if !output.passed() {
            eprintln!("lifecycle child evidence: {}", private.keep().display());
        }
        output.assert_passed(&command);
        print!("{}", String::from_utf8_lossy(&output.stdout));
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        true
    }

    fn fixture_host() -> (SharedHost, HostLease, RuntimePaths, std::path::PathBuf) {
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new(uuid::Uuid::new_v4().to_string()),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: HostIncarnation::new(uuid::Uuid::new_v4().to_string()),
        };
        let paths = RuntimePaths::discover().unwrap();
        let lease = HostLease::acquire(&paths, &proof).unwrap();
        let db_path = paths.directory.join("lifecycle.sqlite3");
        let mut state = HostState::new(proof);
        state.install_model(Registry::at(&db_path).unwrap());
        (Arc::new(HostLock::new(state)), lease, paths, db_path)
    }

    fn wait_until(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready() {
            assert!(
                Instant::now() < deadline,
                "actual lifecycle fixture did not settle"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    struct CensusChild {
        child: Child,
        identity: Process,
        _original: crate::daemon::PinnedProcess,
    }
    impl CensusChild {
        fn start() -> Self {
            let mut child = Command::new("/bin/sh")
                .args(["-c", "IFS= read -r release"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            // This original unreaped Child is blocked on its private stdin.
            let original = match crate::daemon::PinnedProcess::open(child.id()) {
                Ok(original) => original,
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("pin actual census child: {error}");
                }
            };
            let identity = Process::read(child.id() as i32).unwrap();
            Self {
                child,
                identity,
                _original: original,
            }
        }
        fn finish(&mut self) {
            self.child
                .stdin
                .take()
                .unwrap()
                .write_all(b"release\n")
                .unwrap();
            wait_until(|| {
                self.child.try_wait().unwrap().is_some_and(|status| {
                    assert!(status.success());
                    true
                })
            });
            assert!(!self.identity.is_current());
        }
    }
    impl Drop for CensusChild {
        fn drop(&mut self) {
            if !matches!(self.child.try_wait(), Ok(Some(_))) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }

    #[test]
    fn lifecycle_rearms_suspended_custody_and_restores_spawn_admission() {
        if isolated_lifecycle_case() {
            return;
        }
        let (host, _lease, _paths, _) = fixture_host();
        let reservation = child_reaper::reserve().unwrap();
        let mut child = Command::new("/bin/sh")
            .args(["-c", "IFS= read -r release"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let pin = match child_reaper::PinnedChild::of(&child) {
            Ok(pin) => pin,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("pin suspended custody child: {error}");
            }
        };
        let mut stdin = child.stdin.take().unwrap();
        reservation.quarantine();
        reservation.preserve_suspended(child, Some(pin), "fixture");
        assert!(child_reaper::reserve().is_err());

        Lifecycle::testing(Duration::from_secs(600)).maintain(&host, false);
        assert!(!child_reaper::has_suspended_custody());
        assert!(child_reaper::reserve().is_ok());
        stdin.write_all(b"release\n").unwrap();
        wait_until(|| !child_reaper::has_retained_ownership());
    }

    #[test]
    fn lifecycle_paces_retries_of_custody_it_cannot_rearm() {
        if isolated_lifecycle_case() {
            return;
        }
        let (host, _lease, _paths, _) = fixture_host();
        let reservation = child_reaper::reserve().unwrap();
        let mut child = Command::new("/bin/sh")
            .args(["-c", "IFS= read -r release"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        reservation.quarantine();
        reservation.preserve_suspended(child, None, "fixture");
        let mut lifecycle = Lifecycle::testing(Duration::from_secs(600));
        let before = Instant::now();
        let first = lifecycle.maintain(&host, false).unwrap();
        let after = Instant::now();
        assert!(first >= before + RETENTION_RETRY && first <= after + RETENTION_RETRY);
        assert_eq!(lifecycle.maintain(&host, false), Some(first));
        assert!(child_reaper::has_suspended_custody());
        stdin.write_all(b"release\n").unwrap();
    }

    #[test]
    fn production_lifecycle_never_arms_the_idle_timer() {
        if isolated_lifecycle_case() {
            return;
        }
        // SAFETY: this isolated child has not started any host threads yet.
        unsafe { std::env::set_var("CAGENTS_DEVELOPMENT_IDLE_TIMEOUT_SECS", "0") };
        let (host, _lease, _paths, _) = fixture_host();
        assert!(host.lock().unwrap().development_idle());
        assert!(holders_empty());

        let mut lifecycle = Lifecycle::for_identity(false);
        for _ in 0..3 {
            assert!(lifecycle.maintain(&host, false).is_none());
        }
        assert!(lifecycle.idle.deadline.is_none());
        assert!(!host.lock().unwrap().is_shutting_down());

        let mut lifecycle = Lifecycle::for_identity(true);
        assert!(lifecycle.maintain(&host, false).is_some());
        lifecycle.maintain(&host, false);
        assert!(host.lock().unwrap().is_shutting_down());
    }

    #[test]
    fn a_detached_running_terminal_keeps_a_development_daemon_up() {
        if isolated_lifecycle_case() {
            return;
        }
        let (host, _lease, paths, _) = fixture_host();
        let proof = host.lock().unwrap().proof().clone();
        let source = TerminalSession {
            id: TerminalId::new(),
            launch: LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec!["-c".into(), "exec sleep 300".into()],
                working_directory: paths.directory.clone(),
                environment: BTreeMap::new(),
                unset_environment: Default::default(),
            },
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::DetachedSameBoot {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            },
        };
        let recovery = crate::terminal::holder::Recovery {
            source: source.clone(),
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            options: Default::default(),
            execution_environment: None,
            execution_recipe: None,
            archived_history: None,
            launched_ceiling: None,
        };
        let handle = TerminalHandle::spawn(
            source.clone(),
            TerminalConfig {
                holder_recovery: Some(recovery),
                ..Default::default()
            },
            |_| {},
        )
        .unwrap();
        {
            let mut state = host.lock().unwrap();
            state.register_client(1);
            state.reserve_spawn(source.id).unwrap();
            state
                .finish_spawn(1, source, handle.clone(), false)
                .unwrap();
            drop(state.unregister_client(1));
        }

        let mut lifecycle = Lifecycle::testing(Duration::ZERO);
        lifecycle.idle = IdleTimer::new(true, Duration::ZERO);
        for _ in 0..3 {
            lifecycle.maintain(&host, false);
        }
        {
            let state = host.lock().unwrap();
            assert!(!state.development_idle());
            assert!(!state.is_shutting_down());
            assert_eq!(state.list(1).len(), 1);
        }
        assert!(lifecycle.idle.deadline.is_none());
        assert!(!handle.is_completed());

        handle.shutdown().unwrap();
        wait_until(|| handle.is_completed());
    }

    #[test]
    fn idle_census_preserves_dead_holder_live_root_evidence_and_blocks_shutdown() {
        if isolated_lifecycle_case() {
            return;
        }
        let (host, _lease, paths, _) = fixture_host();
        let proof = host.lock().unwrap().proof().clone();
        let directory = paths.directory.join("holders");
        fs::create_dir(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        let mut root = CensusChild::start();
        let mut holder = CensusChild::start();
        holder.finish();
        let record = Record {
            version: 4,
            build: None,
            kind: Kind::Terminal,
            application: crate::instance::APPLICATION_ID.into(),
            boot: proof.boot_id.clone(),
            terminal: TerminalId::new(),
            holder: holder.identity.clone(),
            root: root.identity.clone(),
        };
        record.create(&directory).unwrap();
        let path = directory.join(format!("{}.json", record.terminal));
        let before = fs::read(&path).unwrap();
        let metadata = fs::symlink_metadata(&path).unwrap();
        assert!(!record.holder.is_current() && record.root.is_current());
        assert!(!holders_empty());
        let mut lifecycle = Lifecycle::testing(Duration::ZERO);
        lifecycle.idle = IdleTimer::new(true, Duration::ZERO); // explicit development-mode fixture
        assert!(lifecycle.maintain(&host, false).is_none());
        assert!(!host.lock().unwrap().is_shutting_down());
        assert!(root.child.try_wait().unwrap().is_none());
        assert_eq!(
            fs::read(&path).unwrap(),
            before,
            "absence check must not erase orphan-root evidence"
        );
        let after = fs::symlink_metadata(&path).unwrap();
        assert_eq!(
            (after.dev(), after.ino(), after.mode()),
            (metadata.dev(), metadata.ino(), metadata.mode())
        );
        root.finish();
        assert!(
            !holders_empty(),
            "an unresolved record remains evidence even after its processes exit"
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        fs::remove_file(path).unwrap(); // explicit fixture cleanup, never discovery side effect
        assert!(holders_empty());
        assert!(
            !paths.directory.join("native-holders").exists(),
            "read-only census must not create missing holder directories"
        );
        assert!(lifecycle.maintain(&host, false).is_some());
        lifecycle.maintain(&host, false);
        assert!(
            host.lock().unwrap().is_shutting_down(),
            "clean explicit development idle fixture should still stop"
        );
    }

    #[test]
    fn only_stopped_upgrade_evidence_allows_development_idle_stop() {
        if isolated_lifecycle_case() {
            return;
        }
        use crate::upgrade::handoff::{Chat, Store, UnattachedChat};

        let (host, _lease, paths, _) = fixture_host();
        let source = crate::chat::Session {
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: crate::model::LaunchRecipe {
                    program: "claude".into(),
                    arguments: Vec::new(),
                    working_directory: paths.directory.clone(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some(uuid::Uuid::new_v4().to_string()),
                draft_model: None,
            },
            proof: Some(host.lock().unwrap().proof().clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        let evidence = Chat {
            launch: source.launch.clone(),
            source,
            previous_sources: Vec::new(),
        };
        let store = Arc::new(Store::open(&paths.directory).unwrap());
        let retained = UnattachedChat::new(evidence.clone(), "retained fixture".into());
        store.record_unattached(&[retained], &[]).unwrap();
        host.set_upgrade_evidence(Some(store.clone()));

        let mut lifecycle = Lifecycle::testing(Duration::ZERO);
        lifecycle.idle = IdleTimer::new(true, Duration::ZERO);
        assert!(lifecycle.maintain(&host, false).is_none());
        assert!(!host.lock().unwrap().is_shutting_down());

        let stopped = UnattachedChat::stopped(evidence, "restart stopped".into());
        store
            .record_unattached(std::slice::from_ref(&stopped), &[])
            .unwrap();
        assert!(lifecycle.maintain(&host, false).is_some());
        lifecycle.maintain(&host, false);
        assert!(host.lock().unwrap().is_shutting_down());
        assert_eq!(store.unattached().unwrap(), [stopped.summary]);
    }

    #[test]
    fn holder_absence_census_keeps_missing_unknown_and_unsafe_paths_distinct() {
        let private = crate::fixture_tempdir().unwrap();
        fs::set_permissions(private.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let missing = private.path().join("missing");
        assert!(holder_directory_empty(&missing).unwrap());
        assert!(!missing.exists());
        let directory = private.path().join("holders");
        fs::create_dir(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        for index in 0..8193 {
            fs::File::create(directory.join(format!("old-{index}.closed"))).unwrap();
        }
        let unknown = directory.join("unknown.json");
        fs::write(&unknown, b"not a record; do not delete").unwrap();
        assert!(!holder_directory_empty(&directory).unwrap());
        assert_eq!(fs::read(&unknown).unwrap(), b"not a record; do not delete");
        fs::remove_file(&unknown).unwrap();
        let target = private.path().join("unread-target");
        fs::write(&target, b"preserved").unwrap();
        symlink(&target, &unknown).unwrap();
        assert!(!holder_directory_empty(&directory).unwrap());
        assert_eq!(fs::read(&target).unwrap(), b"preserved");
        fs::remove_file(&unknown).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(holder_directory_empty(&directory).is_err());
        assert_eq!(
            fs::symlink_metadata(&directory).unwrap().mode() & 0o777,
            0o755
        );
        assert!(holder_directory_empty(&directory.join("missing")).is_err());
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        let alias = private.path().join("alias");
        symlink(&directory, &alias).unwrap();
        assert!(holder_directory_empty(&alias).is_err());
        assert!(holder_directory_empty(&alias.join("missing")).is_err());
        assert!(holder_directory_empty(&directory).unwrap());
    }

    #[test]
    fn real_completed_terminal_waits_for_attachment_sqlite_pin_and_query_recovery_before_retirement()
     {
        if isolated_lifecycle_case() {
            return;
        }
        let (host, _lease, paths, db_path) = fixture_host();
        let proof = host.lock().unwrap().proof().clone();
        let source = TerminalSession {
            id: TerminalId::new(),
            launch: LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec![
                    "-c".into(),
                    "printf 'retained-lifecycle-result'; exit 7".into(),
                ],
                working_directory: paths.directory.clone(),
                environment: BTreeMap::new(),
                unset_environment: Default::default(),
            },
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::DetachedSameBoot {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            },
        };
        let recovery = crate::terminal::holder::Recovery {
            source: source.clone(),
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            options: Default::default(),
            execution_environment: None,
            execution_recipe: None,
            archived_history: None,
            launched_ceiling: None,
        };
        let handle = TerminalHandle::spawn(
            source.clone(),
            TerminalConfig {
                holder_recovery: Some(recovery),
                ..Default::default()
            },
            |_| {},
        )
        .unwrap();
        wait_until(|| handle.is_completed());
        let original = handle.holder_identity().unwrap().clone();
        let registry = {
            let mut state = host.lock().unwrap();
            state.register_client(1);
            state.reserve_spawn(source.id).unwrap();
            state
                .finish_spawn(1, source.clone(), handle.clone(), false)
                .unwrap();
            state.services.execution_registry().unwrap()
        };
        let mut lifecycle = Lifecycle::testing(Duration::ZERO);
        lifecycle.maintain(&host, true);
        assert_eq!(
            host.lock().unwrap().list(1).len(),
            1,
            "attached final output must remain available"
        );
        assert!(host.lock().unwrap().terminal_retirements.is_empty());
        assert!(original.holder.is_current());
        registry
            .lock()
            .unwrap()
            .pin_window_terminals(&[source.id])
            .unwrap();
        host.lock().unwrap().detach(1, source.id).unwrap();
        lifecycle.maintain(&host, true);
        assert_eq!(
            host.lock().unwrap().list(1).len(),
            1,
            "saved detached pane must remain listed"
        );
        assert!(host.lock().unwrap().terminal_retirements.is_empty());
        {
            let mut registry = registry.lock().unwrap();
            let generation = registry
                .retention_pin_generation(source.id)
                .unwrap()
                .unwrap();
            registry
                .forget_retention_pin(source.id, &generation)
                .unwrap();
        }
        // An unavailable pin table must defer cleanup rather than infer no
        // saved membership. Preserve its exact published DDL: renaming back
        // leaves a quoted identifier that correctly fails schema admission.
        let fault = rusqlite::Connection::open(&db_path).unwrap();
        let published_pin_sql: String = fault
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE name='terminal_retention_pins'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        fault
            .execute_batch(
                "ALTER TABLE terminal_retention_pins RENAME TO unavailable_retention_pins",
            )
            .unwrap();
        assert!(
            registry
                .lock()
                .unwrap()
                .pinned_terminals(&BTreeSet::from([source.id]))
                .is_err()
        );
        lifecycle.maintain(&host, true);
        assert_eq!(host.lock().unwrap().list(1).len(), 1);
        assert!(host.lock().unwrap().terminal_retirements.is_empty());
        assert!(original.holder.is_current());
        let restored = fault.unchecked_transaction().unwrap();
        restored.execute_batch(&published_pin_sql).unwrap();
        restored
            .execute_batch(
                "INSERT INTO terminal_retention_pins(terminal,generation)
                 SELECT terminal,generation FROM unavailable_retention_pins;
                 DROP TABLE unavailable_retention_pins;",
            )
            .unwrap();
        restored.commit().unwrap();
        assert_eq!(
            fault
                .query_row::<String, _, _>(
                    "SELECT sql FROM sqlite_schema WHERE name='terminal_retention_pins'",
                    [],
                    |row| row.get(0),
                )
                .unwrap(),
            published_pin_sql,
            "fault recovery must restore the authenticated published layout"
        );
        drop(fault);
        assert!(
            registry
                .lock()
                .unwrap()
                .pinned_terminals(&BTreeSet::from([source.id]))
                .expect("restored pin census must pass current-schema admission")
                .is_empty()
        );
        lifecycle.maintain(&host, true);
        assert!(
            host.lock()
                .unwrap()
                .terminal_retirements
                .contains_key(&source.id)
        );
        assert!(
            host.lock().unwrap().attach(1, source.id).is_err(),
            "pending original retirement fences reattachment"
        );
        wait_until(|| {
            lifecycle.maintain(&host, true);
            host.lock().unwrap().list(1).is_empty()
        });
        assert!(host.lock().unwrap().terminal_retirements.is_empty());
        assert!(!original.root.is_current());
        wait_until(|| !original.holder.is_current());
        assert!(crate::terminal::holder::cleanup::confirmed(&source, &original, &proof).unwrap());

        // A second real completed PTY reaches a genuinely Released status while
        // an explicit caller still owns its ticket/response. Automatic cleanup
        // must not steal that authority merely because receipt work is ready.
        let mut explicit_source = source.clone();
        explicit_source.id = TerminalId::new();
        let explicit =
            TerminalHandle::spawn(explicit_source.clone(), TerminalConfig::default(), |_| {})
                .unwrap();
        wait_until(|| explicit.is_completed());
        let ticket = {
            let mut state = host.lock().unwrap();
            state.reserve_spawn(explicit_source.id).unwrap();
            state
                .finish_spawn(1, explicit_source.clone(), explicit.clone(), false)
                .unwrap();
            let reservation = Retirement::explicit_close(explicit.clone());
            let ticket = reservation.ticket;
            state
                .terminal_retirements
                .insert(explicit_source.id, reservation);
            ticket
        };
        explicit.begin_completed_retirement().unwrap();
        wait_until(|| {
            matches!(
                explicit.completed_retirement(&explicit_source, &proof),
                TerminalRetirement::Released
            )
        });
        lifecycle.maintain(&host, true);
        {
            let state = host.lock().unwrap();
            assert!(
                state
                    .list(1)
                    .iter()
                    .any(|descriptor| descriptor.session.id == explicit_source.id)
            );
            let reservation = state
                .terminal_retirements
                .get(&explicit_source.id)
                .expect("automatic settlement stole explicit close");
            assert_eq!(reservation.ticket, ticket);
            assert!(reservation.explicit_close && reservation.handle.same_worker(&explicit));
        }
        let retired = {
            let mut state = host.lock().unwrap();
            let reservation = state
                .terminal_retirements
                .remove(&explicit_source.id)
                .unwrap();
            assert_eq!(reservation.ticket, ticket);
            (
                reservation,
                state.retire_terminal_if_current(explicit_source.id, &explicit),
            )
        };
        drop(retired); // fixture owner settles outside HostState, after proof
        assert!(host.lock().unwrap().list(1).is_empty());
    }

    /// A slow shared request holds the gate's read side. Maintenance must not
    /// queue a writer behind it, or every new reader, including terminal input,
    /// would wait for that unrelated request to finish.
    #[test]
    fn retention_maintenance_never_waits_for_a_slow_request_or_commit() {
        if isolated_lifecycle_case() {
            return;
        }
        fn maintain_unblocked(
            mut lifecycle: Lifecycle,
            host: &SharedHost,
        ) -> (Lifecycle, Option<Instant>) {
            let (done, finished) = std::sync::mpsc::channel();
            let host = host.clone();
            std::thread::spawn(move || {
                let deadline = lifecycle.maintain(&host, true);
                done.send((lifecycle, deadline)).unwrap();
            });
            finished
                .recv_timeout(Duration::from_secs(5))
                .expect("maintenance waited for a slow shared request")
        }
        let (host, _lease, paths, _db_path) = fixture_host();
        let proof = host.lock().unwrap().proof().clone();
        let source = TerminalSession {
            id: TerminalId::new(),
            launch: LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec!["-c".into(), "exit 0".into()],
                working_directory: paths.directory.clone(),
                environment: BTreeMap::new(),
                unset_environment: Default::default(),
            },
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::DetachedSameBoot {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            },
        };
        let recovery = crate::terminal::holder::Recovery {
            source: source.clone(),
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            options: Default::default(),
            execution_environment: None,
            execution_recipe: None,
            archived_history: None,
            launched_ceiling: None,
        };
        let handle = TerminalHandle::spawn(
            source.clone(),
            TerminalConfig {
                holder_recovery: Some(recovery),
                ..Default::default()
            },
            |_| {},
        )
        .unwrap();
        wait_until(|| handle.is_completed());
        let (registry, gate) = {
            let mut state = host.lock().unwrap();
            state.register_client(1);
            state.reserve_spawn(source.id).unwrap();
            state
                .finish_spawn(1, source.clone(), handle.clone(), false)
                .unwrap();
            let registry = state.services.execution_registry().unwrap();
            let gate = state.control_gate.clone();
            drop(state.unregister_client(1));
            (registry, gate)
        };
        registry
            .lock()
            .unwrap()
            .pin_window_terminals(&[source.id])
            .unwrap();
        let slow_request = gate.shared();
        let lifecycle = Lifecycle::testing(Duration::ZERO);

        // A saved pane's expired terminal needs no writer at all.
        let (lifecycle, deadline) = maintain_unblocked(lifecycle, &host);
        assert_eq!(deadline, None, "a pinned terminal arms no deadline");
        assert!(host.lock().unwrap().terminal_retirements.is_empty());

        // A due terminal waits for the gate on a timer instead of queueing.
        {
            let mut registry = registry.lock().unwrap();
            let generation = registry
                .retention_pin_generation(source.id)
                .unwrap()
                .unwrap();
            registry
                .forget_retention_pin(source.id, &generation)
                .unwrap();
        }
        let (lifecycle, deadline) = maintain_unblocked(lifecycle, &host);
        assert!(deadline.is_some_and(|deadline| deadline > Instant::now()));
        assert!(host.lock().unwrap().terminal_retirements.is_empty());

        drop(slow_request);

        // Maintenance shares the accept loop's thread. A durable commit holds
        // the registry across fsync, and must not stop new connections.
        let slow_commit = registry.lock().unwrap();
        let (mut lifecycle, deadline) = maintain_unblocked(lifecycle, &host);
        assert!(deadline.is_some_and(|deadline| deadline > Instant::now()));
        assert!(host.lock().unwrap().terminal_retirements.is_empty());
        assert!(
            gate.try_exclusive().is_some(),
            "no writer outlives maintenance"
        );
        drop(slow_commit);

        lifecycle.maintain(&host, true);
        assert!(!host.lock().unwrap().terminal_retirements.is_empty());
        wait_until(|| {
            matches!(
                handle.completed_retirement(&source, &proof),
                TerminalRetirement::Released
            )
        });

        // Settling needs the same census, and holds the gate while it runs.
        let slow_commit = registry.lock().unwrap();
        let (mut lifecycle, deadline) = maintain_unblocked(lifecycle, &host);
        assert!(deadline.is_some_and(|deadline| deadline > Instant::now()));
        assert_eq!(host.lock().unwrap().list(1).len(), 1);
        assert!(
            gate.try_exclusive().is_some(),
            "no writer outlives settlement"
        );
        drop(slow_commit);

        wait_until(|| {
            lifecycle.maintain(&host, true);
            host.lock().unwrap().list(1).is_empty()
        });
    }

    #[test]
    fn failed_pin_census_schedules_quiet_listener_retry_and_keeps_original_until_recovery() {
        if isolated_lifecycle_case() {
            return;
        }
        let (host, _lease, paths, db_path) = fixture_host();
        let proof = host.lock().unwrap().proof().clone();
        let source = TerminalSession {
            id: TerminalId::new(),
            launch: LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec![
                    "-c".into(),
                    "printf 'retained-lifecycle-result'; exit 7".into(),
                ],
                working_directory: paths.directory.clone(),
                environment: BTreeMap::new(),
                unset_environment: Default::default(),
            },
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::DetachedSameBoot {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            },
        };
        let recovery = crate::terminal::holder::Recovery {
            source: source.clone(),
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            options: Default::default(),
            execution_environment: None,
            execution_recipe: None,
            archived_history: None,
            launched_ceiling: None,
        };
        let handle = TerminalHandle::spawn(
            source.clone(),
            TerminalConfig {
                holder_recovery: Some(recovery),
                ..Default::default()
            },
            |_| {},
        )
        .unwrap();
        wait_until(|| handle.is_completed());
        let original = handle.holder_identity().unwrap().clone();
        let registry = {
            let mut state = host.lock().unwrap();
            state.register_client(1);
            state.reserve_spawn(source.id).unwrap();
            state
                .finish_spawn(1, source.clone(), handle.clone(), false)
                .unwrap();
            let registry = state.services.execution_registry().unwrap();
            drop(state.unregister_client(1));
            registry
        };
        let fault = rusqlite::Connection::open(&db_path).unwrap();
        let published_version: u32 = fault
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        fault
            .pragma_update(None, "user_version", published_version + 1)
            .unwrap();
        assert!(
            registry
                .lock()
                .unwrap()
                .pinned_terminals(&BTreeSet::from([source.id]))
                .is_err()
        );
        let mut lifecycle = Lifecycle::testing(Duration::ZERO);
        let before = Instant::now();
        let retry = lifecycle
            .maintain(&host, false)
            .expect("an uncertain expired census must not leave a quiet listener parked forever");
        let after = Instant::now();
        assert!(retry >= before + RETENTION_RETRY);
        assert!(retry <= after + RETENTION_RETRY);
        assert!(lifecycle.waiting_holders().is_empty());
        {
            let state = host.lock().unwrap();
            assert!(state.clients.is_empty());
            assert_eq!(state.list(1).len(), 1);
            assert!(state.terminals[&source.id].handle.same_worker(&handle));
            assert!(state.terminal_retirements.is_empty());
            assert!(!state.development_idle());
            assert!(!state.is_shutting_down());
        }
        assert!(original.holder.is_current());

        // The scheduled deadline, not another client or holder event, gives
        // the listener a next maintenance turn. Repair the real census and
        // exercise that turn directly; no sleep or fake cleanup authorization.
        fault
            .pragma_update(None, "user_version", published_version)
            .unwrap();
        drop(fault);
        assert!(
            registry
                .lock()
                .unwrap()
                .pinned_terminals(&BTreeSet::from([source.id]))
                .unwrap()
                .is_empty()
        );
        lifecycle.maintain(&host, false);
        {
            let state = host.lock().unwrap();
            let retirement = state.terminal_retirements.get(&source.id).unwrap();
            assert!(retirement.handle.same_worker(&handle));
            assert!(!retirement.explicit_close);
            assert!(retirement.failure.is_none());
        }
        wait_until(|| {
            lifecycle.maintain(&host, false);
            host.lock().unwrap().list(1).is_empty()
        });
        assert!(host.lock().unwrap().terminal_retirements.is_empty());
        assert!(!original.root.is_current());
        wait_until(|| !original.holder.is_current());
        assert!(crate::terminal::holder::cleanup::confirmed(&source, &original, &proof).unwrap());
    }

    #[test]
    fn completed_handoff_replacement_waits_for_durable_ack_and_saved_pin_release() {
        if isolated_lifecycle_case() {
            return;
        }
        let (host, _lease, paths, _) = fixture_host();
        let proof = host.lock().unwrap().proof().clone();
        let replacement = TerminalSession {
            id: TerminalId::new(),
            launch: LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec![
                    "-c".into(),
                    "printf 'handoff-retention-result'; exit 0".into(),
                ],
                working_directory: paths.directory.clone(),
                environment: BTreeMap::new(),
                unset_environment: Default::default(),
            },
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::DetachedSameBoot {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            },
        };
        let mut unrelated = replacement.clone();
        unrelated.id = TerminalId::new();
        let start = |source: &TerminalSession| {
            let handle = TerminalHandle::spawn(
                source.clone(),
                TerminalConfig {
                    holder_recovery: Some(crate::terminal::holder::Recovery {
                        source: source.clone(),
                        previous_sources: Vec::new(),
                        relaunches: Vec::new(),
                        options: Default::default(),
                        execution_environment: None,
                        execution_recipe: None,
                        archived_history: None,
                        launched_ceiling: None,
                    }),
                    ..Default::default()
                },
                |_| {},
            )
            .unwrap();
            wait_until(|| handle.is_completed());
            handle
        };
        let retained = start(&replacement);
        let ordinary = start(&unrelated);
        let original = retained.holder_identity().unwrap().clone();
        let ordinary_original = ordinary.holder_identity().unwrap().clone();
        let chat_id = TerminalId::new();
        assert_ne!(chat_id, replacement.id);
        assert_ne!(chat_id, unrelated.id);
        let registry = {
            let mut state = host.lock().unwrap();
            state.register_client(1);
            state.reserve_spawn(replacement.id).unwrap();
            let descriptor = state
                .finish_spawn(1, replacement.clone(), retained.clone(), false)
                .unwrap();
            state.reserve_spawn(unrelated.id).unwrap();
            state
                .finish_spawn(1, unrelated.clone(), ordinary.clone(), false)
                .unwrap();
            // This is the same receipt constructor and OLD-chat-key/NEW-
            // terminal-value publication used by ChatReturnTerminal. No
            // provider or native runtime is invented: its retired source is
            // metadata, and the replacement is the real PTY above.
            state.chat_handoffs.insert(
                chat_id,
                crate::host::chat::TerminalHandoff::new(
                    crate::chat::Session {
                        id: chat_id,
                        launch: crate::chat::Launch {
                            provider: crate::agent::Provider::Claude,
                            recipe: replacement.launch.clone(),
                            session_id: Some("already-returned-handoff-fixture".into()),
                            draft_model: None,
                        },
                        proof: Some(proof.clone()),
                        terminal: None,
                        owned_codex_listener: None,
                        native_continuity: Default::default(),
                    },
                    descriptor.session,
                    1,
                    BTreeMap::from([(1, false)]),
                    Instant::now() + crate::host::chat::ACKNOWLEDGEMENT_GRACE,
                ),
            );
            state.services.execution_registry().unwrap()
        };
        // Genuine disconnect removes both subscriptions. There is no durable
        // replacement pin yet: only the pending receipt prevents cleanup.
        drop(host.lock().unwrap().unregister_client(1));
        assert!(
            registry
                .lock()
                .unwrap()
                .pinned_terminals(&BTreeSet::from([replacement.id, unrelated.id]))
                .unwrap()
                .is_empty()
        );
        let mut lifecycle = Lifecycle::testing(Duration::ZERO);
        wait_until(|| {
            lifecycle.maintain(&host, false);
            let state = host.lock().unwrap();
            assert!(
                state
                    .terminals
                    .get(&replacement.id)
                    .is_some_and(|record| record.handle.same_worker(&retained))
            );
            assert!(!state.terminal_retirements.contains_key(&replacement.id));
            assert!(state.chat_handoffs.contains_key(&chat_id));
            assert!(original.holder.is_current());
            !state.terminals.contains_key(&unrelated.id)
        });
        wait_until(|| !ordinary_original.holder.is_current());
        assert!(
            crate::terminal::holder::cleanup::confirmed(&unrelated, &ordinary_original, &proof)
                .unwrap()
        );

        host.lock().unwrap().register_client(2);
        // An idempotent acknowledgement for the old source ID cannot consume
        // the replacement receipt or authorize automatic retirement.
        let (response, _, _) = crate::host::client::process_request(
            &host,
            2,
            crate::terminal_ipc::ClientRequest::ChatCommitTerminal {
                terminal_id: chat_id,
            },
        )
        .unwrap();
        assert!(matches!(
            response,
            crate::terminal_ipc::ServerResponse::Accepted
        ));
        lifecycle.maintain(&host, false);
        assert!(host.lock().unwrap().chat_handoffs.contains_key(&chat_id));
        assert!(original.holder.is_current());

        // Match the real ordering: durable saved membership commits BEFORE
        // the normal authenticated handler acknowledges the replacement.
        registry
            .lock()
            .unwrap()
            .pin_window_terminals(&[replacement.id])
            .unwrap();
        let pin = registry
            .lock()
            .unwrap()
            .retention_pin_generation(replacement.id)
            .unwrap()
            .expect("actual committed SQLite pin");
        let (response, _, _) = crate::host::client::process_request(
            &host,
            2,
            crate::terminal_ipc::ClientRequest::ChatCommitTerminal {
                terminal_id: replacement.id,
            },
        )
        .unwrap();
        assert!(matches!(
            response,
            crate::terminal_ipc::ServerResponse::Accepted
        ));
        assert!(!host.lock().unwrap().chat_handoffs.contains_key(&chat_id));
        lifecycle.maintain(&host, false);
        assert!(host.lock().unwrap().terminals.contains_key(&replacement.id));
        assert!(host.lock().unwrap().terminal_retirements.is_empty());
        assert!(
            original.holder.is_current(),
            "saved membership still owns the result"
        );
        // Closing that saved pane removes only its actual captured generation.
        // After both acknowledgement and pin release, normal retirement runs.
        registry
            .lock()
            .unwrap()
            .forget_retention_pin(replacement.id, &pin)
            .unwrap();
        wait_until(|| {
            lifecycle.maintain(&host, false);
            host.lock().unwrap().terminals.is_empty()
        });
        wait_until(|| !original.holder.is_current());
        assert!(
            crate::terminal::holder::cleanup::confirmed(&replacement, &original, &proof).unwrap()
        );
        assert!(host.lock().unwrap().terminal_retirements.is_empty());
    }

    #[test]
    fn stale_terminal_retirement_failures_auto_clear_while_live_pins_stay_preserved_and_named() {
        if isolated_lifecycle_case() {
            return;
        }
        let (host, _lease, paths, _) = fixture_host();
        let proof = host.lock().unwrap().proof().clone();
        let source = TerminalSession {
            id: TerminalId::new(),
            launch: LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec!["-c".into(), "printf 'pinned-result'; exit 0".into()],
                working_directory: paths.directory.clone(),
                environment: BTreeMap::new(),
                unset_environment: Default::default(),
            },
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::DetachedSameBoot {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            },
        };
        let handle =
            TerminalHandle::spawn(source.clone(), TerminalConfig::default(), |_| {}).unwrap();
        wait_until(|| handle.is_completed());
        let registry = {
            let mut state = host.lock().unwrap();
            state.register_client(1);
            state.reserve_spawn(source.id).unwrap();
            state
                .finish_spawn(1, source.clone(), handle.clone(), false)
                .unwrap();
            state.detach(1, source.id).unwrap();
            let mut retirement = Retirement::submitting(handle.clone());
            retirement.failure = Some(
                "A saved pane claimed this terminal while cleanup settled; result retained".into(),
            );
            state.terminal_retirements.insert(source.id, retirement);
            state.services.execution_registry().unwrap()
        };
        handle.begin_completed_retirement().unwrap();
        wait_until(|| {
            matches!(
                handle.completed_retirement(&source, &proof),
                TerminalRetirement::Released
            )
        });

        // 1. While a saved pane genuinely pins the terminal, maintenance and
        // upgrade cleanup preserve it and name the specific terminal in errors.
        registry
            .lock()
            .unwrap()
            .pin_window_terminals(&[source.id])
            .unwrap();
        let pin = registry
            .lock()
            .unwrap()
            .retention_pin_generation(source.id)
            .unwrap()
            .expect("saved pin generation");

        let mut lifecycle = Lifecycle::testing(Duration::ZERO);
        lifecycle.maintain(&host, true);
        assert!(
            host.lock().unwrap().terminals.contains_key(&source.id),
            "a live saved pin must not be removed during maintenance"
        );
        assert!(
            host.lock()
                .unwrap()
                .terminal_retirements
                .contains_key(&source.id)
        );
        let refusal = crate::host::client::process_request(
            &host,
            1,
            crate::terminal_ipc::ClientRequest::UpgradeImpact {
                policy: crate::update::impact::Policy::WhenIdle,
            },
        )
        .unwrap_err();
        assert_eq!(
            refusal.code,
            crate::terminal_ipc::ProtocolErrorCode::TerminalUnavailable
        );
        assert!(
            refusal.message.contains(&source.id.to_string()),
            "upgrade refusal must name the blocking terminal ID: {}",
            refusal.message
        );
        assert!(
            refusal.message.contains("/bin/sh"),
            "upgrade refusal must include the terminal title/program: {}",
            refusal.message
        );
        assert!(
            host.lock().unwrap().terminals.contains_key(&source.id),
            "ensure_upgrade_cleanup must preserve a genuinely pinned terminal"
        );

        // 2. Once the saved pin is released, ensure_upgrade_cleanup auto-clears
        // the stale unreferenced retirement failure without wedging upgrades.
        registry
            .lock()
            .unwrap()
            .forget_retention_pin(source.id, &pin)
            .unwrap();
        let (response, _, _) = crate::host::client::process_request(
            &host,
            1,
            crate::terminal_ipc::ClientRequest::UpgradeImpact {
                policy: crate::update::impact::Policy::WhenIdle,
            },
        )
        .expect("unpinned stale retirement failure must auto-clear before upgrade review");
        assert!(matches!(
            response,
            crate::terminal_ipc::ServerResponse::UpgradeImpact(_)
        ));
        {
            let state = host.lock().unwrap();
            assert!(!state.terminals.contains_key(&source.id));
            assert!(state.terminal_retirements.is_empty());
        }

        // 3. A failed explicit close whose terminal is already gone auto-clears
        // during maintenance rather than wedging shutdown/upgrades forever.
        let ghost_id = TerminalId::new();
        {
            let mut state = host.lock().unwrap();
            let mut ghost = Retirement::explicit_close(handle.clone());
            ghost.failure = Some("Explicit close was interrupted".into());
            state.terminal_retirements.insert(ghost_id, ghost);
        }
        lifecycle.maintain(&host, true);
        assert!(
            host.lock().unwrap().terminal_retirements.is_empty(),
            "stale failed explicit_close without a resident terminal must auto-clear"
        );

        // 4. An active in-flight explicit close (failure == None) is never
        // stolen by upgrade reconciliation; once it fails and the completed
        // terminal is unpinned and detached, reconciliation clears it.
        let mut explicit_source = source.clone();
        explicit_source.id = TerminalId::new();
        let explicit_handle =
            TerminalHandle::spawn(explicit_source.clone(), TerminalConfig::default(), |_| {})
                .unwrap();
        wait_until(|| explicit_handle.is_completed());
        explicit_handle.begin_completed_retirement().unwrap();
        wait_until(|| {
            matches!(
                explicit_handle.completed_retirement(&explicit_source, &proof),
                TerminalRetirement::Released
            )
        });
        {
            let mut state = host.lock().unwrap();
            state.reserve_spawn(explicit_source.id).unwrap();
            state
                .finish_spawn(1, explicit_source.clone(), explicit_handle.clone(), false)
                .unwrap();
            state.terminal_retirements.insert(
                explicit_source.id,
                Retirement::explicit_close(explicit_handle.clone()),
            );
        }
        let pending = crate::host::client::process_request(
            &host,
            1,
            crate::terminal_ipc::ClientRequest::UpgradeImpact {
                policy: crate::update::impact::Policy::WhenIdle,
            },
        )
        .unwrap_err();
        assert!(
            pending.message.contains("pending")
                && pending.message.contains(&explicit_source.id.to_string()),
            "in-flight explicit close must stay pending and named: {}",
            pending.message
        );
        // Once the explicit close fails, an attached live subscriber still
        // preserves the terminal until it detaches.
        {
            let mut state = host.lock().unwrap();
            state
                .terminal_retirements
                .mutate(&explicit_source.id, |entry| {
                    entry.failure = Some("Explicit close timed out".into());
                })
                .unwrap();
        }
        let attached_refusal = crate::host::client::process_request(
            &host,
            1,
            crate::terminal_ipc::ClientRequest::UpgradeImpact {
                policy: crate::update::impact::Policy::WhenIdle,
            },
        )
        .unwrap_err();
        assert!(
            attached_refusal
                .message
                .contains(&explicit_source.id.to_string()),
            "live subscriber pin must stay preserved and named: {}",
            attached_refusal.message
        );
        assert!(
            host.lock()
                .unwrap()
                .terminals
                .contains_key(&explicit_source.id)
        );
        host.lock().unwrap().detach(1, explicit_source.id).unwrap();
        let (response, _, _) = crate::host::client::process_request(
            &host,
            1,
            crate::terminal_ipc::ClientRequest::UpgradeImpact {
                policy: crate::update::impact::Policy::WhenIdle,
            },
        )
        .expect("detached failed explicit_close on released terminal must auto-clear");
        assert!(matches!(
            response,
            crate::terminal_ipc::ServerResponse::UpgradeImpact(_)
        ));
        assert!(host.lock().unwrap().terminal_retirements.is_empty());
        assert!(
            !host
                .lock()
                .unwrap()
                .terminals
                .contains_key(&explicit_source.id)
        );
    }

    #[test]
    fn ready_retirement_settlement_preserves_held_and_cross_id_protected_terminals() {
        let directory = tempfile::tempdir().unwrap();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("lifecycle-protected-test"),
            boot_id: crate::model::BootId::new("lifecycle-protected-boot"),
            host_incarnation: HostIncarnation::new("lifecycle-protected-incarnation"),
        };
        let mut state = HostState::new(proof);
        let db = directory.path().join("model.sqlite3");
        assert!(state.install_model(Registry::at(&db).unwrap()));
        let registry = state.services.execution_registry();
        let host = Arc::new(HostLock::new(state));

        let launch = LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), "exit 0".into()],
            working_directory: directory.path().to_owned(),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        };
        let make_session = || TerminalSession {
            id: TerminalId::new(),
            launch: launch.clone(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: launch.clone(),
                last_exit: None,
            },
        };
        let install_completed = |session: &TerminalSession| {
            let worker = crate::terminal::RenderStreamFixture::new(|_| {});
            worker.complete();
            let mut state = host.lock().unwrap();
            state.register_client(1);
            state.reserve_spawn(session.id).unwrap();
            state
                .finish_spawn(1, session.clone(), worker.handle.clone(), false)
                .unwrap();
            drop(state.unregister_client(1));
            worker
        };
        let attempt_settle = |id: TerminalId, handle: &TerminalHandle, was_failed: bool| {
            let ticket = {
                let mut state = host.lock().unwrap();
                let mut entry = Retirement::submitting(handle.clone());
                if was_failed {
                    entry.failure = Some("earlier failure".into());
                }
                let ticket = entry.ticket;
                state.terminal_retirements.insert(id, entry);
                ticket
            };
            apply_ready_retirements_exclusive(
                &host,
                registry.as_ref(),
                vec![(id, ticket, handle.clone(), Some(Ok(())), was_failed)],
                None,
                None,
            );
        };

        // 1. Individually held original (`hold_original`, not `ids`) stays
        // retained on both fresh and retry settlement passes.
        let held = make_session();
        let held_worker = install_completed(&held);
        host.lock()
            .unwrap()
            .hold_original(held.id, "restore failed".into());
        for was_failed in [false, true] {
            attempt_settle(held.id, &held_worker.handle, was_failed);
            let state = host.lock().unwrap();
            assert!(state.terminals.contains_key(&held.id));
            assert!(state.terminal_retirements[&held.id].failure.is_some());
        }

        // 2. Held agent console, `handoff_terminals` target, and cross-ID chat
        // stay retained until their protection ends, then retire cleanly.
        let source = make_session();
        let source_id = source.id;
        let worker = install_completed(&source);
        let cross_chat_id = TerminalId::new();
        assert_ne!(cross_chat_id, source_id);
        let cross_chat = crate::chat::Session {
            id: cross_chat_id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: launch,
                session_id: Some("lifecycle-cross-id".into()),
                draft_model: None,
            },
            proof: None,
            terminal: Some(Box::new(source)),
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };

        for was_failed in [false, true] {
            host.lock().unwrap().hold_agent(
                source_id,
                crate::host::state::HeldAgent {
                    agent: None,
                    title: None,
                    reason: "console reconnect failed".into(),
                    helper: Process {
                        pid: i32::MAX - 1,
                        start: 1,
                    },
                    sources: Vec::new(),
                    runs: None,
                },
            );
            attempt_settle(source_id, &worker.handle, was_failed);
            assert!(host.lock().unwrap().terminals.contains_key(&source_id));
            host.lock().unwrap().settle_native_adoption(source_id);

            host.lock()
                .unwrap()
                .handoff_terminals
                .insert(source_id, cross_chat_id);
            attempt_settle(source_id, &worker.handle, was_failed);
            assert!(host.lock().unwrap().terminals.contains_key(&source_id));
            host.lock().unwrap().handoff_terminals.remove(&source_id);

            let (chat_handle, _) = crate::chat::runtime::Handle::fixture_remote_attachment_pair();
            let stream = crate::host::chat::presentation::ChatStream::shared(
                chat_handle,
                uuid::Uuid::nil(),
                &cross_chat,
                Default::default(),
                Default::default(),
            );
            host.lock().unwrap().chats.insert(
                cross_chat_id,
                crate::host::chat::Record {
                    console_recipe: None,
                    paired_terminal: None,
                    source_process: None,
                    completion_observed: false,
                    stream,
                },
            );
            attempt_settle(source_id, &worker.handle, was_failed);
            assert!(host.lock().unwrap().terminals.contains_key(&source_id));
            host.lock().unwrap().chats.remove(&cross_chat_id);
        }

        // Once no protection holds `source`, settlement retires it cleanly.
        attempt_settle(source_id, &worker.handle, false);
        let state = host.lock().unwrap();
        assert!(!state.terminals.contains_key(&source_id));
        assert!(!state.terminal_retirements.contains_key(&source_id));
    }
}
