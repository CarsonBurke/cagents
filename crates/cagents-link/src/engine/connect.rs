//! What SSH runs as its `ProxyCommand`: finds or starts this computer's
//! tunnel to the other, has it open a stream, and hands SSH the socket.
//!
//! SSH then talks to the tunnel itself (`ProxyUseFdpass`), so nothing is left
//! copying between them for as long as the connection lasts.
use super::{switched_on, tunnel::Options};
use crate::{failure::Failure, link::Link};
use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
use std::{
    io::{self, IoSlice, Read},
    mem::MaybeUninit,
    os::{
        fd::{AsFd, OwnedFd},
        unix::{
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// The longest a tunnel takes to answer, with some to spare: a connection it
/// had that says nothing, then a dial.
const LIMIT: Duration = Duration::from_secs(14);
/// A tunnel may end just as it is asked, and then the next is started.
const ATTEMPTS: usize = 3;

/// Opens a connection to the other computer's SSH server and passes it over
/// `ssh`, the socket SSH reads it from.
pub fn run(options: &Options, ssh: impl AsFd) -> Result<(), Failure> {
    pass(&open(options)?, ssh).map_err(|_| Failure::Broken)
}

fn open(options: &Options) -> Result<UnixStream, Failure> {
    if !switched_on(&options.settings) {
        return Err(Failure::Off);
    }
    Link::read(&options.link).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => Failure::NotPaired,
        _ => Failure::Unreadable,
    })?;
    let deadline = Instant::now() + LIMIT;
    for _ in 0..ATTEMPTS {
        let mut tunnel = match join(options) {
            Some(tunnel) => tunnel,
            None => start(options).map_err(|_| Failure::Broken)?,
        };
        match reply(&mut tunnel, deadline) {
            Ok(Ok(())) => return Ok(tunnel),
            Ok(Err(failure)) => return Err(failure),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(Failure::NoAnswer);
            }
            Err(_) => {}
        }
    }
    Err(Failure::Broken)
}

fn join(options: &Options) -> Option<UnixStream> {
    UnixStream::connect(&options.socket).ok()
}

/// Starts a tunnel, unless another process just has.
fn start(options: &Options) -> io::Result<UnixStream> {
    let _lock = options.lock()?;
    if let Some(tunnel) = join(options) {
        return Ok(tunnel);
    }
    // Nothing listens, so what is there was left by a tunnel that was killed.
    match std::fs::remove_file(&options.socket) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    // Bound here rather than by the tunnel, so that this process and any
    // after it can connect at once and wait their turn.
    let listener = UnixListener::bind(&options.socket)?;
    let tunnel = join(options).ok_or(io::ErrorKind::ConnectionRefused)?;
    // It outlives this SSH connection and belongs to no terminal, so it takes
    // no environment, directory, process group or output from either.
    Command::new(std::env::current_exe()?)
        .arg("tunnel")
        .arg("--link")
        .arg(&options.link)
        .arg("--socket")
        .arg(&options.socket)
        .arg("--settings")
        .arg(&options.settings)
        .arg("--linger")
        .arg(options.linger.as_secs().to_string())
        .env_clear()
        .current_dir("/")
        .process_group(0)
        .stdin(Stdio::from(OwnedFd::from(listener)))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(tunnel)
}

/// The tunnel's line, read a byte at a time: what follows it is SSH's.
fn reply(tunnel: &mut UnixStream, deadline: Instant) -> io::Result<Result<(), Failure>> {
    let mut line = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        tunnel.set_read_timeout(Some(left))?;
        let mut byte = [0];
        tunnel.read_exact(&mut byte)?;
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
        if line.len() > 1024 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    // The timeout belongs to the socket, which SSH is about to use.
    tunnel.set_read_timeout(None)?;
    serde_json::from_slice(&line).map_err(io::Error::other)
}

/// One byte with the socket attached, as OpenSSH expects it.
fn pass(tunnel: &UnixStream, ssh: impl AsFd) -> io::Result<()> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let descriptors = [tunnel.as_fd()];
    if !control.push(SendAncillaryMessage::ScmRights(&descriptors)) {
        return Err(io::Error::other("no room for a descriptor"));
    }
    rustix::net::sendmsg(ssh, &[IoSlice::new(&[0])], &mut control, SendFlags::empty())?;
    Ok(())
}
