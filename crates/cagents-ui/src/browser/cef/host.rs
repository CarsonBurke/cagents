//! The CEF browser host process: starting it beside this executable, talking
//! to it without ever waiting on it, and stopping it.

use std::{
    collections::VecDeque,
    io,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
        unix::process::CommandExt,
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use cagents::companion::Product;
use cagents_browser::{
    protocol::{self as wire, Event, Request},
    transport::{Channel, Received, above_stdio},
};

/// How long the host may take to close its browsers once asked to stop,
/// after which it is killed. CEF's own shutdown gives up after three seconds.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct Host {
    channel: Channel,
    child: Child,
    /// Requests the socket could not take yet, in order, with what they
    /// carry.
    outbox: VecDeque<(Request, Vec<OwnedFd>)>,
    /// It answered the greeting. Before that, a host-wide failure is why it
    /// couldn't start.
    pub(super) ready: bool,
}

/// Both sides of a pipe for the host's DevTools endpoint: Chromium's, which go
/// on descriptors 3 and 4, and the host's own, which it relays to the daemon.
/// All are numbered 10 or above, so that moving Chromium's clobbers none, and
/// close on exec.
struct DevtoolsPipe {
    browser_reads: OwnedFd,
    browser_writes: OwnedFd,
    from_browser: OwnedFd,
    to_browser: OwnedFd,
}

impl DevtoolsPipe {
    fn new() -> io::Result<Self> {
        let pipe = || -> io::Result<(OwnedFd, OwnedFd)> {
            let mut ends = [0; 2];
            // SAFETY: pipe2 writes two descriptors into the array or fails.
            if unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) } == -1 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: both descriptors were just created and nothing else owns
            // them.
            let (reads, writes) =
                unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };
            Ok((above_stdio(reads)?, above_stdio(writes)?))
        };
        let (browser_reads, to_browser) = pipe()?;
        let (from_browser, browser_writes) = pipe()?;
        Ok(Self {
            browser_reads,
            browser_writes,
            from_browser,
            to_browser,
        })
    }
}

impl Host {
    /// Starts the host and greets it. Its answer arrives as an event. This
    /// window can hand the host a socket to the daemon if it `relays`.
    pub(super) fn spawn(display: Option<wire::Display>, relays: bool) -> Result<Self, String> {
        let program = Product::Browser
            .beside_current()
            .map_err(|error| format!("could not find the browser host: {error}"))?;
        if !program.exists() {
            return Err("the CEF browser host is not installed with this copy of cagents".into());
        }
        let profile = profile()?;
        let (ours, theirs) = Channel::pair().map_err(|error| error.to_string())?;
        // Above 3 and 4, where the DevTools pipe goes.
        let theirs = above_stdio(theirs.into()).map_err(|error| error.to_string())?;
        let inherited = theirs.as_raw_fd();
        // Pages can tell a browser that serves DevTools, so one no agent can
        // reach doesn't.
        let pipe = relays.then(DevtoolsPipe::new).and_then(|pipe| {
            pipe.inspect_err(|error| {
                tracing::warn!(%error, "could not make the browser's DevTools pipe; agents can't drive its panes");
            })
            .ok()
        });
        let numbers: Option<[RawFd; 4]> = pipe.as_ref().map(|pipe| {
            [
                pipe.browser_reads.as_raw_fd(),
                pipe.browser_writes.as_raw_fd(),
                pipe.from_browser.as_raw_fd(),
                pipe.to_browser.as_raw_fd(),
            ]
        });
        let mut command = Command::new(&program);
        command
            .env(wire::SOCKET_ENV, inherited.to_string())
            .env("CAGENTS_BROWSER_PROFILE", &profile)
            .stdin(Stdio::null())
            // Chromium's processes are one group, so stopping can reach all.
            .process_group(0);
        match numbers {
            Some([.., from, to]) => command.env(wire::DEVTOOLS_ENV, format!("{from},{to}")),
            None => command.env_remove(wire::DEVTOOLS_ENV),
        };
        // SAFETY: between fork and exec this only makes async-signal-safe
        // calls on descriptors the child inherited.
        unsafe {
            command.pre_exec(move || {
                // The pair is close-on-exec, so no other child inherits the
                // host's end; this one must.
                if libc::fcntl(inherited, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                // Chromium's pipe is the browser reading 3 and writing 4;
                // dup2 leaves them open across exec, and the originals
                // close.
                if let Some([reads, writes, from, to]) = numbers
                    && (libc::dup2(reads, 3) != 3
                        || libc::dup2(writes, 4) != 4
                        || libc::fcntl(from, libc::F_SETFD, 0) == -1
                        || libc::fcntl(to, libc::F_SETFD, 0) == -1)
                {
                    return Err(io::Error::last_os_error());
                }
                // The client thread lives as long as the process, so the
                // host goes when the UI does, however the UI ends.
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command
            .spawn()
            .map_err(|error| format!("could not start {}: {error}", program.display()))?;
        drop(theirs);
        drop(pipe);
        let mut host = Self {
            channel: ours,
            child,
            outbox: VecDeque::new(),
            ready: false,
        };
        host.send(Request::Hello {
            protocol: wire::PROTOCOL_VERSION,
            display,
            relays,
        });
        Ok(host)
    }

    pub(super) fn socket(&self) -> BorrowedFd<'_> {
        self.channel.as_fd()
    }

    /// Queues a request; it goes as soon as the socket takes it.
    pub(super) fn send(&mut self, request: Request) {
        self.outbox.push_back((request.bounded(), Vec::new()));
    }

    /// Queues a request that carries descriptors.
    pub(super) fn send_with(&mut self, request: Request, fds: Vec<OwnedFd>) {
        self.outbox.push_back((request.bounded(), fds));
    }

    /// Whether requests wait for room in the socket.
    pub(super) fn backlogged(&self) -> bool {
        !self.outbox.is_empty()
    }

    /// Sends what the socket takes without waiting.
    pub(super) fn flush(&mut self) -> io::Result<()> {
        drain(&self.channel, &mut self.outbox)
    }

    /// The next event if one is queued. `Ok(None)` means none is; an
    /// `UnexpectedEof` error means the host is gone.
    pub(super) fn receive(&self) -> io::Result<Option<Received<Event>>> {
        match self.channel.try_recv() {
            Ok(Some(received)) => Ok(Some(received)),
            Ok(None) => Err(io::ErrorKind::UnexpectedEof.into()),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Why the host, whose socket just closed, is gone, as the panes it
    /// served say it. Its exit follows the socket's closing at once.
    pub(super) fn ended(&mut self) -> String {
        let deadline = Instant::now() + Duration::from_millis(250);
        let status = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => break None,
            }
        };
        describe_exit(status)
    }

    /// Asks the host to close its browsers and exit, and kills its process
    /// group if it has not within [`STOP_TIMEOUT`].
    pub(super) fn stop(mut self) {
        let _ = self.flush();
        // The host reads the closed socket as a request to quit.
        let _ = self.channel.shutdown();
        let deadline = Instant::now() + STOP_TIMEOUT;
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        tracing::warn!("the browser host did not stop in time and was killed");
        self.kill();
    }

    /// Kills the host and its subprocesses at once.
    pub(super) fn kill(&mut self) {
        if let Ok(group) = i32::try_from(self.child.id()) {
            // SAFETY: signalling the process group the host leads.
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
        let _ = self.child.wait();
    }

    #[cfg(test)]
    pub(super) fn fixture() -> (Self, Channel) {
        let (ui, peer) = Channel::pair().expect("socketpair for fixture host");
        let child = Command::new("true")
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn dummy child");
        (
            Self {
                channel: ui,
                child,
                outbox: VecDeque::new(),
                ready: true,
            },
            peer,
        )
    }
}

#[cfg(test)]
impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Where the host keeps its profile: cookies, storage and caches, one per
/// cagents instance.
fn profile() -> Result<PathBuf, String> {
    let directory = crate::instance::project_dirs()
        .ok_or("no data directory for the browser profile")?
        .data_dir()
        .join("browser-cef");
    std::fs::create_dir_all(&directory)
        .map_err(|error| format!("could not create {}: {error}", directory.display()))?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("could not protect {}: {error}", directory.display()))?;
    }
    Ok(directory)
}

/// Sends `outbox`'s requests in order until the socket is full.
fn drain(channel: &Channel, outbox: &mut VecDeque<(Request, Vec<OwnedFd>)>) -> io::Result<()> {
    while let Some((request, fds)) = outbox.front() {
        let fds: Vec<_> = fds.iter().map(AsFd::as_fd).collect();
        match channel.try_send(request, &fds) {
            Ok(()) => {
                outbox.pop_front();
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            // One request that doesn't fit is lost, not the host.
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                tracing::warn!(%error, "dropped a request to the browser host");
                outbox.pop_front();
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// What a pane says about a host that exited with `status`.
fn describe_exit(status: Option<std::process::ExitStatus>) -> String {
    use std::os::unix::process::ExitStatusExt;
    match status {
        // The dynamic loader's status when a library is missing: the host
        // never ran.
        Some(status) if status.code() == Some(127) => {
            "The browser couldn't start: its CEF runtime \
            (libcef.so) is missing. Run scripts/cef-dist ensure, or reinstall cagents."
                .to_owned()
        }
        Some(status) => match status.signal() {
            Some(signal) => format!("{} (signal {signal})", super::HOST_GONE),
            None => super::HOST_GONE.to_owned(),
        },
        None => super::HOST_GONE.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    use super::*;

    #[test]
    fn an_exit_says_why_the_host_is_gone() {
        assert!(describe_exit(Some(ExitStatus::from_raw(127 << 8))).contains("libcef.so"));
        assert_eq!(
            describe_exit(Some(ExitStatus::from_raw(libc::SIGSEGV))),
            format!("{} (signal {})", super::super::HOST_GONE, libc::SIGSEGV)
        );
        assert_eq!(describe_exit(None), super::super::HOST_GONE);
        assert_eq!(
            describe_exit(Some(ExitStatus::from_raw(1 << 8))),
            super::super::HOST_GONE
        );
    }

    #[test]
    fn a_request_too_large_to_send_is_dropped_and_the_rest_go() {
        let (ours, theirs) = Channel::pair().unwrap();
        let mut outbox = VecDeque::from([
            (Request::Ping { serial: 1 }, Vec::new()),
            // Queued past `send`, which would have clipped it.
            (
                Request::Navigate {
                    pane: wire::PaneId(1),
                    url: "a".repeat(wire::MAX_MESSAGE),
                    fresh: false,
                },
                Vec::new(),
            ),
            (Request::Ping { serial: 2 }, Vec::new()),
        ]);
        drain(&ours, &mut outbox).unwrap();
        assert!(outbox.is_empty());
        let serials: Vec<_> = std::iter::from_fn(|| theirs.try_recv::<Request>().ok().flatten())
            .map(|received| received.message)
            .collect();
        assert_eq!(
            serials,
            [Request::Ping { serial: 1 }, Request::Ping { serial: 2 }]
        );
    }
}
