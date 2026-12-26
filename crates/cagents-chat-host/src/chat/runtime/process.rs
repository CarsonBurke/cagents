//! OS process lifecycle, detached-work policy, and nonblocking pipe helpers
//! for daemon-owned provider actors.

use std::{
    io::Read,
    os::{
        fd::AsRawFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Child, Command as Process, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use super::super::protocol::{ProcessSpec, TransportSpec};
#[cfg(target_os = "linux")]
use super::provider_exec;
use crate::daemon::owned_children::DetachedWork;

/// `wake` is written when the provider's scope reports a command stopped for
/// memory, so the actor can say so.
pub(super) fn spawn_provider(
    spec: &ProcessSpec,
    stop: &AtomicBool,
    wake: Option<UnixStream>,
    private_temp: bool,
) -> Result<Option<ChildGuard>, String> {
    if matches!(
        spec.transport,
        TransportSpec::History | TransportSpec::UnixWebSocket { .. }
    ) {
        return Ok(None);
    }
    if let Some(context) = &spec.execution {
        context.verify_directory(&spec.working_directory)?;
    }
    let pipes = matches!(spec.transport, TransportSpec::JsonLines);
    let mut process = Process::new(&spec.program);
    process
        .args(&spec.arguments)
        .env_clear()
        // Callers withhold these already; no path may hand a provider the
        // session its daemon or a saved recipe came from.
        .envs(
            spec.environment
                .iter()
                .filter(|(name, _)| !crate::agent::is_session_variable(name)),
        );
    let original = spec
        .execution
        .as_ref()
        .map(|context| {
            let descriptor = context.directory_descriptor();
            if descriptor.is_none() && context.directory_identity()?.is_some() {
                return Err(
                    "Admitted provider context has no original directory descriptor".to_owned(),
                );
            }
            Ok(descriptor)
        })
        .transpose()?
        .flatten();
    let directory = match original {
        Some(directory) => directory,
        None => {
            use std::os::unix::fs::OpenOptionsExt;
            Arc::new(
                std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(crate::fs_safety::DIRECTORY_HANDLE | libc::O_CLOEXEC)
                    .open(&spec.working_directory)
                    .map_err(|error| error.to_string())?,
            )
        }
    };
    let configure = |command: &mut Process| {
        command
            .stdin(if pipes { Stdio::piped() } else { Stdio::null() })
            .stdout(if pipes { Stdio::piped() } else { Stdio::null() })
            .stderr(if pipes { Stdio::piped() } else { Stdio::null() })
            .process_group(0);
        crate::descriptor_limit::inherit(command);
        let directory = directory.clone();
        // SAFETY: fchdir is async-signal-safe; the captured File remains open
        // across fork until the provider execs.
        unsafe {
            command.pre_exec(move || {
                if libc::fchdir(directory.as_raw_fd()) == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            });
        }
    };
    let account_lease =
        crate::account::registry::authorize_command(&process).map_err(|e| e.to_string())?;
    if stop.load(Ordering::Acquire) {
        return Err("Provider startup was cancelled before process creation".into());
    }
    let mut temp = if private_temp {
        use crate::daemon::codex_temp::{PrivateDir, TEMP_ENV_KEYS};

        let inherited = spec.environment.get("TMPDIR").map(std::ffi::OsStr::new);
        let temporary =
            PrivateDir::create_for_launch(inherited, Some(&directory), &spec.working_directory)
                .map_err(|error| {
                    format!("Cannot create private Codex temporary directory: {error}")
                })?;
        process.envs(TEMP_ENV_KEYS.map(|key| (key, temporary.path())));
        Some(temporary)
    } else {
        None
    };
    // A retained actor sweeps its unregistered exited children; this
    // registration keeps the provider's status for its ChildGuard.
    let activity = crate::account::login_activity::Launch::for_program(
        std::ffi::OsStr::new(&spec.program),
        spec.arguments.first().map(std::ffi::OsStr::new),
        Some(&spec.working_directory),
        |key| spec.environment.get(key).map(std::ffi::OsString::from),
        crate::account::login_activity::ProcessKind::Chat,
    );
    let failure = |e| format!("Cannot start {}: {e}", spec.program);
    #[cfg(target_os = "linux")]
    let isolate = |error| format!("Cannot isolate hosted provider {}: {error}", spec.program);
    #[cfg(target_os = "linux")]
    let (child, registration, gate) =
        match crate::daemon::process_scope::HostedScope::for_launch().map_err(isolate)? {
            Some(scope) => {
                let (child, registration, gate) =
                    provider_exec::ExecGate::spawn(configure).map_err(failure)?;
                (child, registration, Some((scope, gate)))
            }
            None => {
                configure(&mut process);
                let (child, registration) =
                    crate::daemon::adopted_orphans::spawn_owned(&mut process).map_err(failure)?;
                (child, registration, None)
            }
        };
    #[cfg(target_os = "macos")]
    let (child, registration, descendants) = {
        drop(wake);
        configure(&mut process);
        if crate::daemon::adopted_orphans::sweeping() {
            let (child, registration, tracker) =
                crate::daemon::adopted_orphans::spawn_tracked(process).map_err(failure)?;
            (child, registration, Some(tracker))
        } else {
            let (child, registration) =
                crate::daemon::adopted_orphans::spawn_owned(&mut process).map_err(failure)?;
            (child, registration, None)
        }
    };
    #[cfg(target_os = "linux")]
    let execed = gate.is_none();
    #[cfg(target_os = "macos")]
    let execed = true;
    if execed && let Some(temporary) = &mut temp {
        temporary.launched();
    }
    let mut child = ChildGuard::new(child, registration)
        .map_err(|e| format!("Cannot retain {} process identity: {e}", spec.program))?;
    #[cfg(target_os = "macos")]
    {
        child.stop_detached = descendants.is_some();
        child.descendants = descendants;
    }
    child.directory = Some(directory);
    child._temp = temp;
    #[cfg(target_os = "linux")]
    if let Some((scope, gate)) = gate {
        let pid = child.child.id();
        let (membership, scope) = scope.enroll_divided(pid).map_err(isolate)?;
        child.scope = scope;
        if stop.load(Ordering::Acquire) {
            return Err("Provider startup was cancelled before exec".into());
        }
        if let Some(temporary) = &mut child._temp {
            temporary.launched();
        }
        child.stop_detached = true;
        gate.release(&process, membership)
            .map_err(|error| format!("Cannot start {}: {error}", spec.program))?;
        child.stop_detached = false;
        if let Some(scope) = &mut child.scope
            && let Err(error) = scope.keep_commands_apart(
                child.identity.process(),
                &[],
                crate::daemon::process_scope::CommandStopReporter::Local(wake),
            )
        {
            tracing::warn!(%error, pid, "cannot monitor provider command cgroups");
        }
    }
    drop(account_lease);
    child.activity = activity.and_then(|activity| activity.started(child.child.id()));
    Ok(Some(child))
}

/// Sole reaper of the provider leader. Observations retain its zombie until
/// every group signal is finished, so its numeric PID/PGID cannot be recycled.
/// An owner's decision about the work its provider detached. Until it
/// decides, each teardown keeps what it did before decisions existed: a
/// direct provider's leaves that work running unless the provider was
/// force-stopped, and a native holder stops it with the provider, unless the
/// provider hung up by itself.
#[derive(Default)]
pub(super) struct DetachedDecision(std::sync::atomic::AtomicU8, AtomicBool, AtomicBool);

impl DetachedDecision {
    /// Something outside cagents killed the provider, such as the system
    /// for memory: what it left would hold that memory, so nothing is spared.
    pub(super) fn force_stopped(&self) {
        self.1.store(true, Ordering::Release);
    }

    pub(super) fn was_force_stopped(&self) -> bool {
        self.1.load(Ordering::Acquire)
    }

    /// The server closed its connection unasked. Its commands run on as after
    /// its own end, as nobody chose to stop them.
    pub(super) fn hung_up(&self) {
        self.2.store(true, Ordering::Release);
    }

    const STOP: u8 = 1;
    const SPARE: u8 = 2;
    #[cfg(target_os = "macos")]
    const UPDATE: u8 = 3;

    #[cfg(target_os = "macos")]
    pub(super) fn commit_update_release(&self) {
        self.0.store(Self::UPDATE, Ordering::Release);
    }

    pub(super) fn decide(&self, detached: DetachedWork) {
        let value = match detached {
            DetachedWork::Stop => Self::STOP,
            DetachedWork::Spare => Self::SPARE,
        };
        #[cfg(target_os = "linux")]
        self.0.store(value, Ordering::Release);
        #[cfg(target_os = "macos")]
        let _ = self
            .0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current != Self::UPDATE).then_some(value)
            });
    }

    pub(super) fn close_holder(
        &self,
        holder: &mut super::super::native_holder::Holder,
        retain: bool,
        parked: Option<&super::super::native_holder::CodexParkedProof>,
    ) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        if self.0.load(Ordering::Acquire) == Self::UPDATE {
            return holder.close_for_update();
        }
        let detached = self.holder();
        holder.close_with_parked_proof(
            retain,
            detached,
            parked.filter(|_| detached == DetachedWork::Spare),
        )
    }

    /// What becomes of the work left by a server that ended on its own: as
    /// with a direct provider, it runs on unless its owner decided to stop it.
    /// The holder still stops it after a force-stop.
    pub(super) fn after_exit(&self) -> DetachedWork {
        self.get().unwrap_or(DetachedWork::Spare)
    }

    /// Releases a holder whose server ended on its own.
    pub(super) fn release_ended(
        &self,
        holder: &mut super::super::native_holder::Holder,
        retain: bool,
    ) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        if self.0.load(Ordering::Acquire) == Self::UPDATE {
            return holder.close_for_update();
        }
        holder.close_inner(retain, self.after_exit())
    }

    pub(super) fn get(&self) -> Option<DetachedWork> {
        match self.0.load(Ordering::Acquire) {
            Self::STOP => Some(DetachedWork::Stop),
            Self::SPARE => Some(DetachedWork::Spare),
            _ => None,
        }
    }

    pub(super) fn holder(&self) -> DetachedWork {
        if self.2.load(Ordering::Acquire) {
            return self.after_exit();
        }
        self.get().unwrap_or(DetachedWork::Stop)
    }
}

pub(super) struct ChildGuard {
    pub(super) child: Child,
    pub(super) identity: crate::pinned_process::PinnedChild,
    pub(super) terminated: bool,
    pub(super) directory: Option<Arc<std::fs::File>>,
    /// The provider's cgroup scope, when the OS user manager provided one.
    pub(super) scope: Option<crate::daemon::process_scope::ProviderScope>,
    /// Whether the provider had been force-stopped, settled by the first
    /// teardown: a retry must not take cagents' own `SIGKILL` for one.
    pub(super) force_stopped: Option<bool>,
    /// Whether teardown also ends the commands the provider detached, as
    /// when its owner decided to stop them.
    pub(super) stop_detached: bool,
    #[cfg(target_os = "macos")]
    pub(super) descendants: Option<crate::daemon::descendants::Tracker>,
    // Dropped after `Drop::drop` has run the final reap in `terminate`.
    _registration: crate::daemon::adopted_orphans::Registration,
    _temp: Option<crate::daemon::codex_temp::PrivateDir>,
    pub(super) activity: Option<crate::account::login_activity::Activity>,
}

impl ChildGuard {
    /// Wait on the original child capability without reaping it or releasing
    /// the process-group identity needed by teardown.
    pub(super) fn observe_exit_within(
        &self,
        grace: Duration,
    ) -> std::io::Result<Option<std::process::ExitStatus>> {
        let deadline = Instant::now() + grace;
        let mut announced = false;
        loop {
            if let Some(status) = self.observed_exit_status()? {
                return Ok(Some(status));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            if announced {
                // Darwin announces an exit a moment before the child can be
                // waited for, and the pin stays ready, so pause, not spin.
                std::thread::sleep(remaining.min(Duration::from_millis(1)));
                continue;
            }
            // The pin stays open throughout this non-reaping observation.
            announced = self
                .identity
                .process()
                .wait_for_exit(remaining)
                .map_err(|error| {
                    std::io::Error::other(format!(
                        "Provider exit capability became unavailable: {error}"
                    ))
                })?;
        }
    }

    /// Capture immediately after spawn, before any code can reap this child.
    pub(super) fn new(
        mut child: Child,
        registration: crate::daemon::adopted_orphans::Registration,
    ) -> std::io::Result<Self> {
        // Our freshly spawned, unreaped child: its PID remains reserved even
        // if it has exited.
        let identity = match crate::pinned_process::PinnedChild::of(&child) {
            Ok(identity) => identity,
            Err(error) => {
                // Startup has not handed the child to another owner. Keep the
                // leader unreaped while cleaning its original process group.
                // SAFETY: kill takes scalar arguments. The unreaped leader
                // keeps its pid, and so its group's, from being reused.
                let group_cleanup =
                    if unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) } == 0 {
                        Ok(())
                    } else {
                        let error = std::io::Error::last_os_error();
                        if error.raw_os_error() == Some(libc::ESRCH) {
                            Ok(())
                        } else {
                            Err(std::io::Error::new(
                                error.kind(),
                                format!("process group: {error}"),
                            ))
                        }
                    };
                let cleanup = child
                    .kill()
                    .and_then(|()| child.wait().map(|_| ()))
                    .and(group_cleanup);
                return Err(match cleanup {
                    Ok(()) => error,
                    Err(cleanup) => std::io::Error::new(
                        error.kind(),
                        format!("{error}; provider startup cleanup is unconfirmed: {cleanup}"),
                    ),
                });
            }
        };
        Ok(Self {
            child,
            identity,
            terminated: false,
            force_stopped: None,
            stop_detached: false,
            #[cfg(target_os = "macos")]
            descendants: None,
            directory: None,
            scope: None,
            _registration: registration,
            _temp: None,
            activity: None,
        })
    }

    /// Test fixtures spawn through the same ownership registration.
    #[cfg(test)]
    pub(super) fn spawn(command: &mut Process) -> Self {
        let (child, registration) = crate::daemon::adopted_orphans::spawn_owned(command).unwrap();
        Self::new(child, registration).unwrap()
    }

    pub(super) fn observed_exit_status(&self) -> std::io::Result<Option<std::process::ExitStatus>> {
        // The pin identifies the original child despite numeric PID reuse.
        // WNOWAIT leaves all reaping to terminate below.
        self.identity
            .exit_status(libc::WEXITED | libc::WNOHANG | libc::WNOWAIT)
    }

    pub(super) fn terminate(&mut self) -> std::io::Result<()> {
        if self.terminated {
            return Ok(());
        }
        // ECHILD or another observation failure does not establish authority
        // over the old numeric group. Refuse before any signal in that case.
        let ended = self.observed_exit_status()?;
        // Something outside cagents force-stopped the provider, such as the
        // system for memory: a closed or finished chat is not, whether or
        // not it ignores the signals below.
        let force_stopped = *self.force_stopped.get_or_insert_with(|| {
            ended.is_some_and(|status| {
                std::os::unix::process::ExitStatusExt::signal(&status) == Some(libc::SIGKILL)
            })
        });
        let pid = self.child.id() as i32;
        #[cfg(target_os = "macos")]
        let signal_group = |signal| crate::process::identity::signal_unreaped_group(pid, signal);
        #[cfg(target_os = "linux")]
        let signal_group = |signal| {
            // SAFETY: the sole-reaper guard keeps our leader unreaped until
            // after both signals, reserving its numeric group identity.
            if unsafe { libc::kill(-pid, signal) } == 0 {
                return Ok(());
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                Ok(())
            } else {
                Err(error)
            }
        };
        signal_group(libc::SIGTERM)?;
        let deadline = Instant::now() + super::super::TERMINATE_GRACE;
        while Instant::now() < deadline {
            if self.observed_exit_status()?.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        // Signal any remaining original group members while the exited
        // leader still pins the ID, then perform the sole final reap.
        signal_group(libc::SIGKILL)?;
        #[cfg(target_os = "macos")]
        let descendants = {
            let timeout = Duration::from_secs(2);
            // While the leader still reserves its ID, attempt cleanup of
            // both the original group and exact known descendants. Failure in
            // either path must not stop the other from ending known work.
            self.identity.signal(libc::SIGKILL)?;
            let group = crate::process::identity::finish_unreaped_group(pid, timeout);
            let detached = if let Some(tracker) = &mut self.descendants
                && (force_stopped || self.stop_detached)
            {
                tracker.stop_known(timeout)
            } else {
                Ok(())
            };
            group.and(detached)
        };
        // Commands in process groups of their own outlive that signal. A
        // force-stopped provider's would hold memory the system needed, with
        // no agent left to use them, so they end with it, as do those of an
        // owner that decided to stop them. Otherwise they outlive the chat,
        // as a process the agent detached asked to.
        if (force_stopped || self.stop_detached)
            && let Some(scope) = self.scope.as_mut()
            && let Err(error) = scope.end()
        {
            tracing::warn!(%error, "commands the provider left could not be ended");
        }
        self.child.wait()?;
        self.terminated = true;
        if let Some(activity) = self.activity.take() {
            activity.reaped();
        }
        #[cfg(target_os = "macos")]
        descendants?;
        Ok(())
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}

pub(super) fn next_newline(bytes: &[u8], scanned: &mut usize) -> Option<usize> {
    let start = *scanned;
    match bytes[start..].iter().position(|byte| *byte == b'\n') {
        Some(offset) => Some(start + offset),
        None => {
            *scanned = bytes.len();
            None
        }
    }
}

/// A command whose acknowledgement waits until its staged write reaches the
/// provider transport.
pub(super) enum FlushedCommand {
    Acknowledge {
        /// Declared before `hold_written` so dropping an unflushed command
        /// disconnects `reply` before releasing the courier caller's `written`
        /// signal, preserving the ordering expected by `begin_courier_prompt`.
        reply: super::CommandReply,
        /// Boxed so `FlushedCommand` stays compact for ordinary writes.
        review_note: Option<Box<super::Item>>,
        hold_written: Option<crossbeam_channel::Sender<()>>,
    },
    /// Notifies a deferred courier steer caller once its write has flushed.
    NotifyWritten(crossbeam_channel::Sender<()>),
}

/// One serialized frame waiting for the provider's stdin or WebSocket.
pub(super) struct QueuedWrite {
    pub(super) bytes: Vec<u8>,
    /// See [`super::super::protocol::Adapter::expendable_write`].
    pub(super) expendable: bool,
    pub(super) queued_turn: Option<QueuedPromptWrite>,
    pub(super) on_flush: Vec<FlushedCommand>,
}

pub(super) struct QueuedPromptWrite {
    pub(super) request: u64,
    pub(super) item_ids: Vec<String>,
}

/// How long a closed provider's output is read for after it exits, for
/// whatever it wrote last.
pub(super) const REMAINING_OUTPUT_WAIT: Duration = Duration::from_secs(1);

pub(super) fn nonblocking(fd: &impl AsRawFd) -> Result<(), String> {
    let raw = fd.as_raw_fd();
    let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

/// Once the provider exits, drain only what is already buffered. A descendant
/// can keep the pipe open or continue writing after the provider is gone.
pub(super) fn limit_to_buffered_pipe_bytes(
    pipe: &mut std::io::Take<impl Read + AsRawFd>,
) -> std::io::Result<()> {
    if pipe.limit() != 0 {
        let mut bytes: libc::c_int = 0;
        // SAFETY: FIONREAD writes the readable byte count into this int.
        if unsafe { libc::ioctl(pipe.get_ref().as_raw_fd(), libc::FIONREAD, &raw mut bytes) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        pipe.set_limit(bytes as u64);
    }
    Ok(())
}
