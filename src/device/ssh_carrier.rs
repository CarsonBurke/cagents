//! OpenSSH implementation of the device window carrier.

use super::shared_ssh::{self, Admission, Destination, DialLock, Plan, Route, scope::Scope};
use super::*;
use std::{
    fs::File,
    os::fd::OwnedFd,
    process::{Child, ExitStatus},
    sync::atomic::{AtomicBool, Ordering},
    time::SystemTime,
};

pub(super) struct SshCarrier;

impl Carrier for SshCarrier {
    fn diagnostics(&self) -> CarrierDiagnostics {
        CarrierDiagnostics::Ssh
    }

    fn admit(
        &self,
        device: &Device,
        no_start: bool,
        waiting_since: Option<SystemTime>,
    ) -> Admission {
        Destination::of(&device.host).map_or(Admission::Start(Plan::default()), |destination| {
            destination.admission(
                no_start,
                waiting_since,
                shared_ssh::leads_shared_masters,
                SystemTime::now(),
            )
        })
    }

    fn connect(&self, device: &Device, no_start: bool, plan: Plan) -> Result<Link, StartFailure> {
        let mut command = session_ssh(&device.host, &plan.route);
        command
            .args(["--", &device.host])
            .arg(remote_command(device, no_start));
        spawn_shared_link(command, plan).map_err(start_failure)
    }

    fn forward_legacy(&self, transport: &Arc<Transport>, stream: UnixStream) -> io::Result<()> {
        forward(transport, stream)
    }

    fn close_bridge(&self, transport: &Transport) {
        // Only streams of this transport can own these private masters.
        // One overall deadline bounds cleanup independently of pool size.
        let deadline = Instant::now() + MASTER_EXIT_TIMEOUT;
        let masters = transport
            .pool
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len();
        for control in (0..masters).filter_map(|index| control_path(&transport.directory, index)) {
            if Instant::now() < deadline
                && Path::new(&control).exists()
                && let Ok(mut exit) = ssh(&transport.device.host, Some(&control))
                    .args(["-O", "exit", "--", &transport.device.host])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
            {
                while matches!(exit.try_wait(), Ok(None)) {
                    if Instant::now() >= deadline {
                        let _ = exit.kill();
                        let _ = exit.wait();
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }
            let _ = fs::remove_file(control);
        }
    }
}

fn start_failure(error: io::Error) -> StartFailure {
    StartFailure {
        carrier: CarrierDiagnostics::Ssh,
        error,
    }
}

pub(super) fn remote_command(device: &Device, no_start: bool) -> String {
    let arguments = if no_start {
        "--no-start daemon bridge --multiplex"
    } else {
        "daemon bridge --multiplex"
    };
    // This session has no private control socket to report a successful login.
    // Send a receipt before executable lookup, leaving stdout for frames.
    // Some /bin/sh implementations do not accept options on exec.
    let script = format!(
        "printf '\\n%s\\n' {} >&2; case \"$1\" in -*) command -- \"$@\" ;; *) exec \"$@\" ;; esac",
        quote(BRIDGE_LOGIN_MARKER)
    );
    let command = remote_cli_command(&device.executable, arguments);
    format!("/bin/sh -c {} cagents {command}", quote(&script))
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
pub(super) fn spawn_link(command: Command) -> io::Result<Link> {
    spawn_shared_link(command, Plan::default())
}

/// Spawns a session's SSH as `plan` says. A dial that finds the device down
/// records it at the plan's destination and one that reaches it clears it,
/// and the plan's dial lock is held until either.
pub(super) fn spawn_shared_link(command: Command, plan: Plan) -> io::Result<Link> {
    spawn_scoped_link(command, plan, &shared_ssh::scope::USER)
}

/// [`spawn_shared_link`], suspecting `scope` when a dial that led through it
/// ends as one whose scope failed would.
pub(super) fn spawn_scoped_link(
    mut command: Command,
    plan: Plan,
    scope: &'static Scope,
) -> io::Result<Link> {
    let dialled = SystemTime::now();
    let child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut lifecycle = SshLink {
        child: Some(child),
        exit: None,
        stderr: None,
        diagnostics: None,
        destination: plan.destination,
        route: plan.route,
        dial: Arc::new(Mutex::new(Dial {
            lock: plan.dial,
            reached: false,
        })),
        refused: Arc::new(AtomicBool::new(false)),
        dialled,
        scope,
    };
    let child = lifecycle.child.as_mut().unwrap();
    let owned = |fd: Option<OwnedFd>| {
        fd.map(File::from)
            .ok_or_else(|| io::Error::other("SSH pipe unavailable"))
    };
    let input = owned(child.stdin.take().map(OwnedFd::from))?;
    let output = owned(child.stdout.take().map(OwnedFd::from))?;
    lifecycle.stderr = Some(owned(child.stderr.take().map(OwnedFd::from))?);
    Ok(Link {
        input,
        output,
        diagnostics: CarrierDiagnostics::Ssh,
        peer_reached: false,
        lifecycle: Box::new(lifecycle),
    })
}

struct SshLink {
    child: Option<Child>,
    exit: Option<ExitStatus>,
    stderr: Option<File>,
    diagnostics: Option<(Arc<Cancellation>, thread::JoinHandle<ForwardingDiagnostics>)>,
    destination: Option<Destination>,
    route: Route,
    dial: Arc<Mutex<Dial>>,
    /// The shared master refused the session, as at sshd's `MaxSessions`,
    /// and SSH connected on its own instead.
    refused: Arc<AtomicBool>,
    dialled: SystemTime,
    scope: &'static Scope,
}

/// What OpenSSH says when the master's connection refuses another session,
/// as at sshd's `MaxSessions`, before it connects on its own.
const SESSION_REFUSED: &[u8] = b"Session open refused";

/// What a session's dial has come to.
struct Dial {
    /// Held from a dial until the device's login receipt arrives, it is
    /// greeted, or it has ended, its record written.
    lock: Option<DialLock>,
    /// The device was reached, and that recorded.
    reached: bool,
}

/// The device was reached: records that once, clearing its down record, and
/// only then lets go of `dial`, so nothing waiting on it reads the old
/// record.
fn reached(dial: &Mutex<Dial>, destination: Option<&Destination>) {
    // The records are written outside the mutex, which the session's other
    // thread may be waiting on, but with the dial lock still held.
    let (first, lock) = {
        let mut dial = dial.lock().unwrap_or_else(|p| p.into_inner());
        (
            !std::mem::replace(&mut dial.reached, true),
            dial.lock.take(),
        )
    };
    if first && let Some(destination) = destination {
        destination.clear_down(SystemTime::now());
    }
    drop(lock);
}

impl SshLink {
    fn stop_child(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            self.exit = child.wait().ok();
        }
    }

    fn collect_diagnostics(&mut self) -> ForwardingDiagnostics {
        self.diagnostics
            .take()
            .map_or_else(ForwardingDiagnostics::default, |(stop, worker)| {
                stop.cancel();
                worker.join().unwrap_or_default()
            })
    }
}

impl LinkLifecycle for SshLink {
    fn start_diagnostics(&mut self, status: &Arc<StreamStatus>) -> io::Result<()> {
        let stderr = self.stderr.take().expect("SSH diagnostics start once");
        nonblocking(&stderr)?;
        let stop = Arc::new(Cancellation::new()?);
        let (diagnostics_stop, status) = (stop.clone(), status.clone());
        let (dial, refused) = (self.dial.clone(), self.refused.clone());
        let destination = self.destination.clone();
        let worker = thread::Builder::new()
            .name("cagents-device-stderr".into())
            .spawn(move || {
                capture_observed_diagnostics(stderr, &diagnostics_stop, &status, &mut |seen| {
                    // Logged in, the device is reachable, and a master SSH
                    // started already listens for others to join.
                    if seen.logged_in {
                        reached(&dial, destination.as_ref());
                    }
                    if seen
                        .tail
                        .windows(SESSION_REFUSED.len())
                        .any(|window| window == SESSION_REFUSED)
                    {
                        refused.store(true, Ordering::Relaxed);
                    }
                })
            })?;
        self.diagnostics = Some((stop, worker));
        Ok(())
    }

    fn greeted(&mut self) {
        reached(&self.dial, self.destination.as_ref());
    }

    /// A session that joined a master has a little while to reach the
    /// device, unless the master refused it and SSH connected on its own.
    fn reach_within(&self) -> Option<Duration> {
        (matches!(self.route, Route::Join(_)) && !self.refused.load(Ordering::Relaxed))
            .then_some(shared_ssh::JOIN_REACH)
    }

    /// Retires the master the session went through, unless it never did:
    /// one that refused another session is busy, not dead.
    fn unanswered(&mut self) {
        if self.refused.load(Ordering::Relaxed) {
            return;
        }
        if let (Some(destination), Some(master)) = (&self.destination, self.route.master())
            && let Err(error) = destination.retire(master.generation)
        {
            tracing::debug!(%error, "could not retire the shared SSH connection");
        }
    }

    fn poll_end(&mut self, force: bool) -> bool {
        if let Some(child) = &mut self.child {
            match child.try_wait() {
                Ok(Some(exit)) => {
                    self.exit = Some(exit);
                    self.child = None;
                }
                Ok(None) if !force => return false,
                _ => self.stop_child(),
            }
        }
        true
    }

    fn finish(
        mut self: Box<Self>,
        transport: &Transport,
        status: &StreamStatus,
        greeting: Greeting,
    ) -> LinkEnd {
        let detail = self.collect_diagnostics();
        let greeted = greeting == Greeting::Accepted;
        if !transport.cancelled.is_cancelled()
            && (greeting == Greeting::Incompatible || unsupported(self.exit, &detail, greeted))
        {
            return LinkEnd::Legacy;
        }
        let device = &transport.device;
        let (unreachable, diagnostic) = match self.exit {
            Some(exit) => ssh_exit_diagnostics(
                device,
                exit,
                &detail,
                !greeted && status.reached().is_none(),
            ),
            None => {
                let host = CarrierDiagnostics::Ssh.peer_label(device);
                let diagnostic = if detail.text.is_empty() {
                    format!("the session with {host} ended")
                } else {
                    format!("the session with {host} ended: {}", detail.text)
                };
                (None, diagnostic)
            }
        };
        // Only what says the device cannot be reached from this computer:
        // a login refused here may be let in from another process. A paired
        // computer is reached the same way from each.
        if let (Some(reason), Some(destination)) = (&unreachable, &self.destination)
            && let reason = reason.to_string()
            && (device.peer().is_some() || network_failure(&reason))
            && let Err(error) = destination.record_down(&reason, self.dialled, SystemTime::now())
        {
            tracing::debug!(%error, "could not record that the device is down");
        }
        // SSH exits 255 for any failure of its own, so a dial that led
        // through a scope and ended otherwise before the login receipt either
        // had no scope or failed on the device, as where the account's shell
        // refuses logins. Only a trial can tell which.
        if matches!(self.route, Route::Lead(_))
            && status.reached().is_none()
            && self
                .exit
                .and_then(|exit| exit.code())
                .is_some_and(|code| code != 255)
        {
            self.scope.suspect(&detail.text);
        }
        // Only now, so a session waiting on this dial finds its record.
        self.dial.lock().unwrap_or_else(|p| p.into_inner()).lock = None;
        LinkEnd::Failed(StreamFailure {
            unreachable,
            diagnostic: Some(diagnostic),
            ..StreamFailure::default()
        })
    }
}

impl Drop for SshLink {
    fn drop(&mut self) {
        self.stop_child();
        self.collect_diagnostics();
    }
}

/// Whether a session ended because the device's cagents knows no
/// multiplexing: clap refuses `--multiplex`, or `--no-start` before it.
pub(in crate::device) fn unsupported(
    exit: Option<std::process::ExitStatus>,
    detail: &ForwardingDiagnostics,
    greeted: bool,
) -> bool {
    !greeted
        && exit.is_some_and(|exit| exit.code() == Some(2))
        && detail.text.lines().chain(detail.tail.lines()).any(|line| {
            let line = line.trim_start();
            let line = line.strip_prefix("cagents: ").unwrap_or(line);
            line.starts_with("error: unexpected argument '--multiplex'")
                || line.starts_with("error: unexpected argument '--no-start'")
        })
}
