//! `cagents-browser --self-test`: draws a page with the snapshot host.
//!
//! Loading libcef proves little about an installation: Chromium also needs
//! its data, resource and locale files beside the host, its subprocesses and
//! its sandbox. Drawing a page uses them all and needs no desktop, so the
//! release checks run this in each installed package.

use std::{
    io,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
        unix::{fs::DirBuilderExt, process::CommandExt},
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use crate::{
    protocol::{self as wire, Event, Request, SnapshotOutcome, SnapshotView},
    snapshot::png_size,
    transport::{self, Channel},
};

/// A page with a block of color and text on it, and the same page without:
/// equally large, so their images differ only by what was drawn.
const PAGE: &str = "<!doctype html><style>html,body{margin:0;font:32px sans-serif}\
    div{height:200px;background:#2a6;color:#fff}</style><div>cagents</div>";
const EMPTY: &str = "<!doctype html><style>html,body{margin:0}div{height:200px}</style><div></div>";

const VIEW: SnapshotView = SnapshotView {
    width: 320,
    max_height: 480,
    scale: 1.0,
    dark: false,
};

/// How long the host may take to start, which reads libcef from a cold disk.
const START: Duration = Duration::from_secs(45);
/// How long one page may take: the host gives up on it before this.
const DRAW: Duration = Duration::from_secs(20);

/// Starts this executable as a snapshot host and has it draw a page, which
/// must come back the size it was laid out at and not blank. The error says
/// what went wrong.
pub fn run() -> Result<(), String> {
    let host = Host::start()?;
    check(&host).inspect_err(|_| host.print_log())
}

fn check(host: &Host) -> Result<(), String> {
    host.greet()?;
    let page = host.draw(1, PAGE)?;
    let empty = host.draw(2, EMPTY)?;
    for image in [&page, &empty] {
        if png_size(image) != Some((320, 200)) {
            return Err(format!(
                "a page 320 by 200 pixels was drawn as {:?}",
                png_size(image)
            ));
        }
    }
    if page == empty {
        return Err("the page was drawn blank".into());
    }
    Ok(())
}

struct Host {
    channel: Channel,
    child: Child,
    profile: PathBuf,
}

impl Host {
    fn start() -> Result<Self, String> {
        // Short, because Chromium's socket goes in it and a socket's path is
        // limited to 107 bytes.
        let profile = std::env::temp_dir().join(format!("cagents-st-{}", std::process::id()));
        // Refuses a directory that is already there, which might be another
        // person's; the host is given only one made here.
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&profile)
            .map_err(|error| format!("create {}: {error}", profile.display()))?;
        let started = Self::spawn(&profile);
        let (channel, child) = match started {
            Ok(started) => started,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&profile);
                return Err(format!("start the snapshot host: {error}"));
            }
        };
        Ok(Self {
            channel,
            child,
            profile,
        })
    }

    fn greet(&self) -> Result<(), String> {
        // A host that failed at once has closed its end, having said why.
        let _ = self.send(
            &Request::Hello {
                protocol: wire::PROTOCOL_VERSION,
                display: None,
                relays: false,
            },
            &[],
        );
        match self.next(Instant::now() + START)?.0 {
            Event::Ready { .. } => Ok(()),
            Event::Failed { message, .. } => Err(message),
            other => Err(format!("the snapshot host answered {other:?}")),
        }
    }

    /// Prints the end of Chromium's log, which goes with the profile.
    fn print_log(&self) {
        const LINES: usize = 40;
        let Ok(log) = std::fs::read(self.profile.join("cef.log")) else {
            return;
        };
        let log = String::from_utf8_lossy(&log);
        let lines: Vec<_> = log.lines().collect();
        for line in &lines[lines.len().saturating_sub(LINES)..] {
            eprintln!("cef.log: {line}");
        }
    }

    fn spawn(profile: &std::path::Path) -> io::Result<(Channel, Child)> {
        let (ours, theirs) = Channel::pair()?;
        let theirs = transport::above_stdio(theirs.into())?;
        let number = theirs.as_raw_fd();
        let mut command = Command::new(std::env::current_exe()?);
        command
            .env(wire::ROLE_ENV, wire::SNAPSHOT_ROLE)
            .env(wire::SOCKET_ENV, number.to_string())
            .env("CAGENTS_BROWSER_PROFILE", profile)
            // Chromium leaves some of its temporary files behind.
            .env("TMPDIR", profile)
            .env_remove(wire::DEVTOOLS_ENV)
            .stdin(Stdio::null())
            .process_group(0);
        // SAFETY: only clears close-on-exec on the socket, which stays open
        // in this process until the child has started.
        unsafe {
            command.pre_exec(move || {
                let socket = BorrowedFd::borrow_raw(number);
                rustix::io::fcntl_setfd(socket, rustix::io::FdFlags::empty())?;
                Ok(())
            });
        }
        Ok((ours, command.spawn()?))
    }

    fn send(&self, request: &Request, fds: &[BorrowedFd<'_>]) -> Result<(), String> {
        self.channel
            .send(request, fds)
            .map_err(|error| format!("ask the snapshot host: {error}"))
    }

    fn next(&self, deadline: Instant) -> Result<(Event, Vec<OwnedFd>), String> {
        loop {
            match self.channel.try_recv::<Event>() {
                Ok(Some(received)) => return Ok((received.message, received.fds)),
                Ok(None) => return Err("the snapshot host stopped".into()),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                // It closed its end with a request unread. What it sent
                // before that comes next.
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
                Err(error) => return Err(format!("read the snapshot host: {error}")),
            }
            if Instant::now() >= deadline {
                return Err("the snapshot host didn't answer in time".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The PNG the host draws of `page`.
    fn draw(&self, job: u64, page: &str) -> Result<Vec<u8>, String> {
        let attached = transport::sealed_bytes("cagents-browser-self-test", page.as_bytes())
            .map_err(|error| format!("attach the page: {error}"))?;
        self.send(&Request::Snapshot { job, view: VIEW }, &[attached.as_fd()])?;
        let deadline = Instant::now() + DRAW;
        loop {
            let (event, fds) = self.next(deadline)?;
            match event {
                Event::Snapshot {
                    job: answered,
                    outcome,
                } if answered == job => {
                    return match (outcome, fds.first()) {
                        (SnapshotOutcome::Drawn { .. }, Some(image)) => {
                            transport::attached_bytes(image, wire::MAX_SNAPSHOT_IMAGE)
                                .map_err(|error| format!("read the drawn page: {error}"))
                        }
                        (SnapshotOutcome::Drawn { .. }, None) => {
                            Err("the drawn page has no image".into())
                        }
                        (SnapshotOutcome::Failed { reason, .. }, _) => Err(reason),
                    };
                }
                Event::Failed { message, .. } => return Err(message),
                _ => {}
            }
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.channel.shutdown();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !matches!(self.child.try_wait(), Ok(Some(_))) {
            std::thread::sleep(Duration::from_millis(20));
        }
        // Still unreaped if it hasn't exited, so the group is still its own.
        if matches!(self.child.try_wait(), Ok(None))
            && let Some(group) = rustix::process::Pid::from_raw(self.child.id().cast_signed())
        {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
            let _ = self.child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}
