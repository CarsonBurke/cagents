//! Kills a daemon that would come back by itself.

use super::{RuntimePaths, SUPERVISOR_NAME};
use crate::pinned_process::PinnedProcess;
use std::{
    fs::{self, Metadata},
    io,
    path::Path,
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
    let mut ending = supervisors(&lease, daemon.pid())?;
    // The supervisor goes first, or it starts another daemon. A daemon that
    // loses it starts another supervisor, but only after a moment.
    kill(&ending)?;
    daemon.signal(libc::SIGKILL)?;
    if !daemon.wait_for_exit_until(deadline)? {
        return Ok(false);
    }
    while !ending.is_empty() {
        for supervisor in &ending {
            if !supervisor.wait_for_exit_until(deadline)? {
                return Ok(false);
            }
        }
        // One that the daemon had only just started.
        ending = supervisors(&lease, daemon.pid())?;
        kill(&ending)?;
    }
    Ok(true)
}

fn kill(processes: &[PinnedProcess]) -> io::Result<()> {
    for process in processes {
        process.signal(libc::SIGKILL)?;
    }
    Ok(())
}

/// The supervisors that keep `lease` for the next daemon, or were started by
/// `daemon` and are about to.
fn supervisors(lease: &Metadata, daemon: u32) -> io::Result<Vec<PinnedProcess>> {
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

fn supervisor(
    process: &Path,
    pid: u32,
    lease: &Metadata,
    daemon: u32,
) -> io::Result<Option<PinnedProcess>> {
    let name = fs::read(process.join("comm"))?;
    if name.trim_ascii_end() != SUPERVISOR_NAME.to_bytes() {
        return Ok(None);
    }
    let pinned = PinnedProcess::open(pid)?;
    let started_by_it = crate::process::stat::parent_of(process)? == daemon;
    Ok((started_by_it || pinned.holds_open(lease)?).then_some(pinned))
}
