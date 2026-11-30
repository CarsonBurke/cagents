//! The CEF browser host process: starting it beside this executable, talking
//! to it without ever waiting on it, and stopping it.

use std::{
    collections::VecDeque,
    io,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd},
        unix::process::CommandExt,
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use cagents::companion::Product;
use cagents_browser::{
    protocol::{self as wire, Event, Request},
    transport::{Channel, Received},
};

/// How long the host may take to close its browsers once asked to stop,
/// after which it is killed. CEF's own shutdown gives up after three seconds.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct Host {
    channel: Channel,
    child: Child,
    /// Requests the socket could not take yet, in order.
    outbox: VecDeque<Request>,
}

impl Host {
    /// Starts the host and greets it. Its answer arrives as an event.
    pub(super) fn spawn(display: wire::Display) -> Result<Self, String> {
        let program = Product::Browser
            .beside_current()
            .map_err(|error| format!("could not find the browser host: {error}"))?;
        if !program.exists() {
            return Err("the CEF browser host is not installed with this copy of cagents".into());
        }
        let profile = profile()?;
        let (ours, theirs) = Channel::pair().map_err(|error| error.to_string())?;
        let inherited = theirs.as_fd().as_raw_fd();
        let mut command = Command::new(&program);
        command
            .env(wire::SOCKET_ENV, inherited.to_string())
            .env("CAGENTS_BROWSER_PROFILE", &profile)
            .stdin(Stdio::null())
            // Chromium's processes are one group, so stopping can reach all.
            .process_group(0);
        // SAFETY: between fork and exec this only makes async-signal-safe
        // calls on a descriptor the child inherited.
        unsafe {
            command.pre_exec(move || {
                // The pair is close-on-exec, so no other child inherits the
                // host's end; this one must.
                if libc::fcntl(inherited, libc::F_SETFD, 0) == -1 {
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
        let mut host = Self {
            channel: ours,
            child,
            outbox: VecDeque::new(),
        };
        host.send(Request::Hello {
            protocol: wire::PROTOCOL_VERSION,
            display,
        });
        Ok(host)
    }

    pub(super) fn socket(&self) -> BorrowedFd<'_> {
        self.channel.as_fd()
    }

    /// Queues a request; it goes as soon as the socket takes it.
    pub(super) fn send(&mut self, request: Request) {
        self.outbox.push_back(request);
    }

    /// Whether requests wait for room in the socket.
    pub(super) fn backlogged(&self) -> bool {
        !self.outbox.is_empty()
    }

    /// Sends what the socket takes without waiting.
    pub(super) fn flush(&mut self) -> io::Result<()> {
        while let Some(request) = self.outbox.front() {
            match self.channel.try_send(request, &[]) {
                Ok(()) => {
                    self.outbox.pop_front();
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        Ok(())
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
}

/// Where the host keeps its profile: cookies, storage and caches, one per
/// cagents instance, apart from the Servo browser's.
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
