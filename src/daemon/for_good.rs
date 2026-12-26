//! Kills a daemon that would come back by itself.

use super::{RuntimePaths, SUPERVISOR_NAME};
use crate::pinned_process::PinnedProcess;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::{
    fs::{self, Metadata},
    io,
    time::{Duration, Instant},
};

/// Kills `daemon` together with its supervisor, and says whether both are gone
/// within `patience`. For a daemon that is meant to end without closing what
/// it hosts. The caller holds the launch fence, so that nothing else starts.
///
/// # Errors
///
/// Returns the underlying error when the processes can't be read or signalled.
pub fn kill_for_good(
    paths: &RuntimePaths,
    daemon: &PinnedProcess,
    patience: Duration,
) -> io::Result<bool> {
    let deadline = Instant::now() + patience;
    let lease = fs::metadata(&paths.lock)?;
    // The supervisor goes first, or it starts another daemon. A daemon that
    // loses it starts another supervisor, but only after a moment.
    let ending = kill_supervisors(&lease, Some(daemon.pid()))?;
    daemon.signal(libc::SIGKILL)?;
    for process in std::iter::once(daemon).chain(&ending) {
        if !process.wait_for_exit_until(deadline)? {
            return Ok(false);
        }
    }
    end_supervisors_until(&lease, deadline)
}

/// Kills whatever keeps the lease for a daemon that is gone, and says whether
/// it ended within `patience`. A supervisor that the daemon had only just
/// started gets the lease a moment later, so whoever waits for the lease calls
/// this until it is free. The caller holds the launch fence.
///
/// # Errors
///
/// Returns the underlying error when the processes can't be read or signalled.
pub fn end_supervisors(paths: &RuntimePaths, patience: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + patience;
    end_supervisors_until(&fs::metadata(&paths.lock)?, deadline)
}

fn end_supervisors_until(lease: &Metadata, deadline: Instant) -> io::Result<bool> {
    loop {
        let ending = kill_supervisors(lease, None)?;
        if ending.is_empty() {
            return Ok(true);
        }
        for supervisor in &ending {
            if !supervisor.wait_for_exit_until(deadline)? {
                return Ok(false);
            }
        }
    }
}

/// Kills the supervisors that keep `lease` for the next daemon, or were
/// started by `daemon` and are about to.
fn kill_supervisors(lease: &Metadata, daemon: Option<u32>) -> io::Result<Vec<PinnedProcess>> {
    let found = supervisors(lease, daemon)?;
    for supervisor in &found {
        supervisor.signal(libc::SIGKILL)?;
    }
    Ok(found)
}

#[cfg(target_os = "linux")]
fn supervisors(lease: &Metadata, daemon: Option<u32>) -> io::Result<Vec<PinnedProcess>> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry.file_name().to_str().and_then(|pid| pid.parse().ok()) else {
            continue;
        };
        match supervisor(&entry.path(), pid, lease, daemon) {
            Ok(supervisor) => found.extend(supervisor),
            // It ended meanwhile, or is another user's.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) || error.raw_os_error() == Some(libc::ESRCH) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(found)
}

#[cfg(target_os = "linux")]
fn supervisor(
    process: &Path,
    pid: u32,
    lease: &Metadata,
    daemon: Option<u32>,
) -> io::Result<Option<PinnedProcess>> {
    // It gives itself its name only after a moment, but has this from the start.
    let arguments = fs::read(process.join("cmdline"))?;
    if !arguments.starts_with(SUPERVISOR_NAME.to_bytes_with_nul()) {
        return Ok(None);
    }
    let pinned = PinnedProcess::open(pid)?;
    let started_by_it = match daemon {
        Some(daemon) => crate::process::stat::parent_of(process)? == daemon,
        None => false,
    };
    Ok((started_by_it || pinned.holds_open(lease)?).then_some(pinned))
}

#[cfg(target_os = "macos")]
fn supervisors(lease: &Metadata, daemon: Option<u32>) -> io::Result<Vec<PinnedProcess>> {
    let mut found = Vec::new();
    for pid in crate::process::table::list(super::current_uid())? {
        if pid <= 1 || pid == std::process::id() {
            continue;
        }
        match supervisor(pid, lease, daemon) {
            Ok(supervisor) => found.extend(supervisor),
            // It ended, changed hands, or is protected by the system.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::PermissionDenied
                        | io::ErrorKind::WouldBlock
                ) || error.raw_os_error() == Some(libc::ESRCH) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(found)
}

#[cfg(any(target_os = "macos", test))]
const ARGUMENT_EIO_ATTEMPTS: usize = 5;
#[cfg(target_os = "macos")]
const ARGUMENT_EIO_PAUSE: Duration = Duration::from_millis(2);

#[cfg(any(target_os = "macos", test))]
fn is_supervisor_from_arguments<F>(mut read_first_argument: F, pause: Duration) -> io::Result<bool>
where
    F: FnMut() -> io::Result<Option<Vec<u8>>>,
{
    for attempt in 1..=ARGUMENT_EIO_ATTEMPTS {
        match read_first_argument() {
            Ok(first) => return Ok(first.as_deref() == Some(SUPERVISOR_NAME.to_bytes())),
            // Darwin's KERN_PROCARGS2 answers EIO while a process is mid-exec
            // or tearing down its address space. Retry briefly so a starting
            // supervisor is not missed, then skip exiting processes.
            Err(error) if error.raw_os_error() == Some(libc::EIO) => {
                if attempt == ARGUMENT_EIO_ATTEMPTS {
                    return Ok(false);
                }
                if !pause.is_zero() {
                    std::thread::sleep(pause);
                }
            }
            // Darwin answers EINVAL for zombies, exiting, and protected processes.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::PermissionDenied
                        | io::ErrorKind::InvalidInput
                        | io::ErrorKind::InvalidData
                ) || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

#[cfg(target_os = "macos")]
fn supervisor(
    pid: u32,
    lease: &Metadata,
    daemon: Option<u32>,
) -> io::Result<Option<PinnedProcess>> {
    // Darwin does not let a process rename itself; its first argument stays
    // SUPERVISOR_NAME from exec on.
    let is_supervisor = |pid| {
        is_supervisor_from_arguments(
            || {
                crate::process::inspect::arguments(pid)
                    .map(|arguments| arguments.arguments.into_iter().next())
            },
            ARGUMENT_EIO_PAUSE,
        )
    };
    if !is_supervisor(pid)? {
        return Ok(None);
    }
    let pinned = PinnedProcess::open(pid)?;
    let started_by_it = match daemon {
        Some(daemon) => {
            let kernel_pid = libc::pid_t::try_from(pid).map_err(io::Error::other)?;
            let record = crate::process::table::record(kernel_pid)?;
            if record.start != Some(pinned.started_ticks()) {
                return Ok(None);
            }
            record.bsd.pbsi_ppid == daemon
        }
        None => false,
    };
    if !(started_by_it || pinned.holds_open(lease)?) {
        return Ok(None);
    }
    // Re-verify the pinned process is still the supervisor before signalling it.
    if !is_supervisor(pid)? || pinned.exited()? {
        return Ok(None);
    }
    Ok(Some(pinned))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_argument_eio_retries_and_still_detects_a_starting_supervisor() {
        let mut attempts = 0;
        let found = is_supervisor_from_arguments(
            || {
                attempts += 1;
                if attempts < 3 {
                    Err(io::Error::from_raw_os_error(libc::EIO))
                } else {
                    Ok(Some(SUPERVISOR_NAME.to_bytes().to_vec()))
                }
            },
            Duration::ZERO,
        )
        .unwrap();
        assert!(found);
        assert_eq!(attempts, 3);
    }

    #[test]
    fn persistent_argument_eio_skips_exiting_process_without_failing() {
        let mut attempts = 0;
        let found = is_supervisor_from_arguments(
            || {
                attempts += 1;
                Err(io::Error::from_raw_os_error(libc::EIO))
            },
            Duration::ZERO,
        )
        .unwrap();
        assert!(!found);
        assert_eq!(attempts, ARGUMENT_EIO_ATTEMPTS);
    }

    #[test]
    fn unexpected_argument_error_still_propagates() {
        let error = is_supervisor_from_arguments(
            || Err(io::Error::from_raw_os_error(libc::ENOMEM)),
            Duration::ZERO,
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOMEM));
    }
}
