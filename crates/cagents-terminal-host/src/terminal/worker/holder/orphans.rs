//! The orphans a holder adopts.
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
//! pin reports and which it reaps there as before. Darwin has no subreaper,
//! so nothing is adopted there.

use super::*;
use crate::daemon::child_events::ChildEvents;

/// Children created to signal their exit with something other than
/// `SIGCHLD`, such as a `CLONE_PARENT` child of the root, are waited for too.
#[cfg(target_os = "linux")]
const ANY_EXIT_SIGNAL: libc::c_int = libc::__WALL;
#[cfg(not(target_os = "linux"))]
const ANY_EXIT_SIGNAL: libc::c_int = 0;

pub(super) struct Orphans {
    events: ChildEvents,
}

impl Orphans {
    /// Watches for exited children. On Linux this blocks `SIGCHLD` for the
    /// signalfd, so call it before the holder starts any thread; the root's
    /// spawn restores an empty signal mask before its exec.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub(super) fn watch() -> io::Result<Self> {
        Ok(Self {
            events: ChildEvents::new()?,
        })
    }

    /// After reaping the root, only ECHILD proves its whole family is gone.
    /// Every surviving branch still has a live child of this subreaper at
    /// its head, regardless of session changes or intervening forks.
    #[cfg(target_os = "linux")]
    pub(super) fn reap_to_empty() -> bool {
        reap_children(libc::WNOHANG)
    }

    /// A failed anonymous launch has no recovery endpoint. Keep waiting for
    /// its family after closing the master, including the root if still alive.
    #[cfg(target_os = "linux")]
    pub(super) fn wait_until_empty() {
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
    pub(super) fn reap(&self, root: Option<libc::pid_t>) {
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
