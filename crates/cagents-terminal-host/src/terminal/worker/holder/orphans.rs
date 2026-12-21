//! The orphans and detached descendants a holder tracks.
//!
//! On Linux a holder makes itself its root's child subreaper before it starts
//! the root, so a process the terminal leaves behind when its parent exits is
//! reparented to the holder rather than to the user's service manager or init.
//! The terminal's whole process family then stays inside the holder's
//! process tree, which is what lets a close confirm that family from the
//! holder's tree instead of from every process on the host
//! (`close_processes::tree`).
//!
//! Adopting orphans makes the holder their reaper. Its poll loops watch for
//! child exits and reap every exited child except the root, whose exit its
//! pin reports and which it reaps there as before.
//!
//! Darwin has no subreaper, so a holder there attaches a `kqueue` descendant
//! tracker (`EVFILT_PROC` `NOTE_FORK | NOTE_EXIT`) to its parked root before
//! exec together with a per-launch custody environment marker. Fork wakes
//! record descendants before reparenting, and failed-start checks combine
//! tracked descendants, marker-attributed reparented jobs and session members.

use super::*;

/// Per-launch environment marker used on macOS to keep reparented jobs tied to
/// their terminal holder across failed startup. Always scrubbed when launching
/// a nested terminal.
pub(in crate::terminal::worker) const CUSTODY_MARKER_ENV: &str = "CAGENTS_TERMINAL_CUSTODY";

#[cfg(target_os = "linux")]
use crate::daemon::child_events::ChildEvents;

/// Children created to signal their exit with something other than
/// `SIGCHLD`, such as a `CLONE_PARENT` child of the root, are waited for too.
#[cfg(target_os = "linux")]
const ANY_EXIT_SIGNAL: libc::c_int = libc::__WALL;

#[cfg(target_os = "linux")]
pub(super) struct Orphans {
    events: ChildEvents,
}

#[cfg(target_os = "linux")]
impl Orphans {
    /// Watches for exited children. On Linux this blocks `SIGCHLD` for the
    /// signalfd, so call it before the holder starts any thread; the root's
    /// spawn restores an empty signal mask before its exec.
    pub(super) fn watch() -> io::Result<Self> {
        Ok(Self {
            events: ChildEvents::new()?,
        })
    }

    pub(super) fn adopts_orphans(&self) -> bool {
        true
    }

    /// After reaping the root, only ECHILD proves its whole family is gone.
    /// Every surviving branch still has a live child of this subreaper at
    /// its head, regardless of session changes or intervening forks.
    pub(super) fn reap_to_empty(&mut self, _root: libc::pid_t) -> bool {
        reap_children(libc::WNOHANG)
    }

    /// A failed anonymous launch has no recovery endpoint. Keep waiting for
    /// its family after closing the master, including the root if still alive.
    pub(super) fn wait_until_empty(&mut self, _root: libc::pid_t) {
        // waitpid can only report exit, EINTR or ECHILD here. On any other
        // error, keep this owner alive and retry without spinning.
        while !reap_children(0) {
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// Readable once a child may have exited.
    pub(super) fn readiness(&self) -> RawFd {
        self.events.fd()
    }

    /// Reaps every exited child except an unreaped `root`, which stays for
    /// its pin's caller to reap. A root that is waiting to be reaped can hide
    /// other exited children from this, so call it again after reaping it.
    pub(super) fn reap(&mut self, root: Option<libc::pid_t>) {
        if let Err(error) = self.events.drain() {
            tracing::warn!(%error, "terminal holder cannot read its child exits");
        }
        loop {
            // SAFETY: an all-zero siginfo_t is a valid value to overwrite.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: info is writable; WNOWAIT leaves the child unreaped.
            if unsafe {
                libc::waitid(
                    libc::P_ALL,
                    0,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT | ANY_EXIT_SIGNAL,
                )
            } != 0
            {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            // SAFETY: waitid filled in an exited child, or left info zeroed.
            let pid = unsafe { info.si_pid() };
            if pid == 0 || Some(pid) == root {
                return;
            }
            // SAFETY: pid is this holder's exited, unreaped child.
            while unsafe {
                libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG | ANY_EXIT_SIGNAL)
            } == -1
                && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
            {}
        }
    }

    pub(super) fn capture_pre_reap_survivors(&mut self, _root: libc::pid_t) -> Vec<ExitedSurvivor> {
        Vec::new()
    }
}

#[cfg(target_os = "macos")]
const FORK_OBSERVE_INTERVAL: Duration = Duration::from_millis(250);

#[cfg(target_os = "macos")]
pub(super) struct Orphans {
    tracker: crate::daemon::descendants::Tracker,
    last_observe: Option<Instant>,
}

#[cfg(target_os = "macos")]
impl Orphans {
    /// Installs a descendant watch on the parked root before it execs user
    /// code, paired with this launch's custody environment marker.
    pub(super) fn attach(root_pid: libc::pid_t, marker: Vec<u8>) -> io::Result<Self> {
        Ok(Self {
            tracker: crate::daemon::descendants::Tracker::attach_with_marker(root_pid, marker)?,
            last_observe: None,
        })
    }

    pub(super) fn adopts_orphans(&self) -> bool {
        false
    }

    pub(super) fn readiness(&self) -> RawFd {
        self.tracker.fd()
    }

    pub(super) fn reap(&mut self, _root: Option<libc::pid_t>) {
        if let Err(error) = self
            .tracker
            .observe_throttled(&mut self.last_observe, FORK_OBSERVE_INTERVAL)
        {
            tracing::debug!(%error, "terminal holder could not observe macOS descendants");
        }
    }

    pub(super) fn reap_to_empty(&mut self, root: libc::pid_t) -> bool {
        matches!(self.tracker.has_live_jobs(root), Ok(false))
    }

    pub(super) fn wait_until_empty(&mut self, root: libc::pid_t) {
        let mut poll_ms: libc::c_int = 100;
        while !self.reap_to_empty(root) {
            let mut target = libc::pollfd {
                fd: self.tracker.fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one live pollfd pointing at this tracker's kqueue.
            let polled = unsafe { libc::poll(&mut target, 1, poll_ms) };
            if polled > 0 {
                // A tracked process exited or forked; re-check promptly.
                poll_ms = 100;
            } else if polled == 0 {
                poll_ms = (poll_ms * 2).min(1_000);
            } else if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                thread::sleep(Duration::from_millis(100));
            }
        }
    }

    pub(super) fn capture_pre_reap_survivors(&mut self, root: libc::pid_t) -> Vec<ExitedSurvivor> {
        self.tracker
            .live_pre_reap_survivors(root, super::super::close_processes::MAX_PINNED_FAMILY)
            .into_iter()
            .map(|member| ExitedSurvivor {
                pid: member.pid,
                group: member.group,
                start: member.start,
            })
            .collect()
    }

    pub(super) fn capture_tracked_survivors(&mut self) -> Vec<ExitedSurvivor> {
        self.tracker
            .live_tracked_survivors(super::super::close_processes::MAX_PINNED_FAMILY)
            .into_iter()
            .map(|member| ExitedSurvivor {
                pid: member.pid,
                group: member.group,
                start: member.start,
            })
            .collect()
    }
}

#[cfg(target_os = "linux")]
fn reap_children(options: libc::c_int) -> bool {
    loop {
        // SAFETY: this dedicated holder is the sole waiter. The root status
        // was already collected, or its failed launch can no longer use it.
        match unsafe { libc::waitpid(-1, std::ptr::null_mut(), options | ANY_EXIT_SIGNAL) } {
            0 => return false,
            -1 => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return error.raw_os_error() == Some(libc::ECHILD);
                }
            }
            _ => {}
        }
    }
}
