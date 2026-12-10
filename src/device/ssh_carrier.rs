//! OpenSSH implementation of the device window carrier.

use super::*;
use std::{
    fs::File,
    os::fd::OwnedFd,
    process::{Child, ExitStatus},
};

pub(super) struct SshCarrier;

impl Carrier for SshCarrier {
    fn diagnostics(&self) -> CarrierDiagnostics {
        CarrierDiagnostics::Ssh
    }

    fn connect(&self, device: &Device, no_start: bool) -> Result<Link, StartFailure> {
        let mut command = ssh(None);
        command
            .args(["--", &device.host])
            .arg(remote_command(device, no_start));
        spawn_link(command).map_err(start_failure)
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
                && let Ok(mut exit) = ssh(Some(&control))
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

pub(super) fn spawn_link(mut command: Command) -> io::Result<Link> {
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
        let worker = thread::Builder::new()
            .name("cagents-device-stderr".into())
            .spawn(move || capture_diagnostics(stderr, &diagnostics_stop, &status))?;
        self.diagnostics = Some((stop, worker));
        Ok(())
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
        let host = &transport.device.host;
        let (unreachable, diagnostic) = match self.exit {
            Some(exit) => {
                ssh_exit_diagnostics(host, exit, &detail, !greeted && status.reached().is_none())
            }
            None => {
                let diagnostic = if detail.text.is_empty() {
                    format!("the session with {host} ended")
                } else {
                    format!("the session with {host} ended: {}", detail.text)
                };
                (None, diagnostic)
            }
        };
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
