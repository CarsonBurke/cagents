//! Whether Chromium's sandbox can run here, decided before CEF starts.
//!
//! On Linux, Chromium sandboxes its renderers, and its GPU and utility
//! processes, in user, PID and network namespaces of their own under
//! seccomp-bpf. cagents ships no setuid `chrome-sandbox`, so the sandbox
//! needs unprivileged user namespaces. Where those are refused, Chromium
//! started with its sandbox on aborts ("No usable sandbox!"), so the pane
//! host asks first, in a child process that tries what Chromium will, and
//! runs its pages unsandboxed where it fails, telling the person why. The
//! snapshot host never runs without it.

use std::{ffi::CStr, io, path::Path};

use crate::protocol::{self as wire, Unsandboxed};

/// The kernel settings that explain a refusal, as `/proc/sys` has them;
/// `None` where the kernel has no such setting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settings {
    /// `kernel.apparmor_restrict_unprivileged_userns`.
    pub apparmor_restrict: Option<u64>,
    /// `kernel.unprivileged_userns_clone`, which Debian's and some other
    /// distributions' kernels add.
    pub userns_clone: Option<u64>,
    /// `user.max_user_namespaces`.
    pub max_user_namespaces: Option<u64>,
}

impl Settings {
    pub fn read() -> Self {
        Self::read_from(Path::new("/proc/sys"))
    }

    fn read_from(root: &Path) -> Self {
        let read = |name: &str| {
            std::fs::read_to_string(root.join(name))
                .ok()?
                .trim()
                .parse()
                .ok()
        };
        Self {
            apparmor_restrict: read("kernel/apparmor_restrict_unprivileged_userns"),
            userns_clone: read("kernel/unprivileged_userns_clone"),
            max_user_namespaces: read("user/max_user_namespaces"),
        }
    }

    /// Why user namespaces were refused, as far as these settings say.
    pub fn explain(self) -> Unsandboxed {
        if self.apparmor_restrict.is_some_and(|value| value != 0) {
            Unsandboxed::AppArmor
        } else if self.userns_clone == Some(0) {
            Unsandboxed::UsernsCloneOff
        } else if self.max_user_namespaces == Some(0) {
            Unsandboxed::NoUserNamespaces
        } else {
            Unsandboxed::Refused
        }
    }
}

/// Why the pane host can't run its pages in Chromium's sandbox, or `None`
/// when it can: [`wire::SANDBOX_ENV`] turned it off, or [`refused`]. Call
/// it before CEF starts.
pub fn unavailable() -> Option<Unsandboxed> {
    if std::env::var_os(wire::SANDBOX_ENV).is_some_and(|value| value == wire::SANDBOX_OFF) {
        return Some(Unsandboxed::TurnedOff);
    }
    refused()
}

/// Why this system won't let Chromium's sandbox run, or `None` when it
/// will: the host runs as root, or a child couldn't make the namespaces
/// Chromium needs.
pub fn refused() -> Option<Unsandboxed> {
    // Chromium refuses to sandbox anything as root.
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return Some(Unsandboxed::Root);
    }
    match namespaces_work() {
        Ok(true) => None,
        Ok(false) => Some(Settings::read().explain()),
        Err(error) => {
            eprintln!("cagents-browser: could not check for user namespaces: {error}");
            Some(Settings::read().explain())
        }
    }
}

/// How the probe's child ended, by the step that failed.
const PASSED: i32 = 0;

/// Whether a child of this process can do what Chromium's namespace
/// sandbox does: make a user namespace and map itself into it, make PID
/// and network namespaces inside it, and, without capabilities, make
/// another user namespace, as Chromium's own check
/// (`Credentials::CanCreateProcessInNewUserNS`) last does. An AppArmor
/// profile that allows user namespaces applies to this executable, so the
/// child, a fork of it, is held to the same policy as Chromium's zygote.
pub fn namespaces_work() -> io::Result<bool> {
    // Everything the child uses is made here: after a fork, a process that
    // had threads may only make async-signal-safe calls.
    // SAFETY: getuid and getgid have no preconditions.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let uid_map = format!("{uid} {uid} 1\n");
    let gid_map = format!("{gid} {gid} 1\n");
    // SAFETY: the child only makes raw system calls on memory made above,
    // then exits without unwinding or running destructors.
    let pid = unsafe { libc::fork() };
    match pid {
        -1 => Err(io::Error::last_os_error()),
        0 => {
            // SAFETY: as above.
            let code = unsafe { try_namespaces(uid_map.as_bytes(), gid_map.as_bytes()) };
            // SAFETY: _exit ends the child at once.
            unsafe { libc::_exit(code) }
        }
        pid => {
            let mut status = 0;
            loop {
                // SAFETY: waits for the child just forked, which only this
                // reaps.
                if unsafe { libc::waitpid(pid, &raw mut status, 0) } == pid {
                    break;
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
            Ok(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == PASSED)
        }
    }
}

/// The probe's child: each step Chromium's sandbox takes, returning the
/// number of the first that fails, or [`PASSED`].
///
/// # Safety
///
/// Only in a child just forked: it changes the calling process's
/// namespaces and capabilities for good.
unsafe fn try_namespaces(uid_map: &[u8], gid_map: &[u8]) -> i32 {
    // SAFETY: a single-threaded child may unshare its user namespace.
    if unsafe { libc::unshare(libc::CLONE_NEWUSER) } != 0 {
        return 1;
    }
    // Kernels before 3.19 have no setgroups file, and need none.
    // SAFETY: writes made before the fork.
    let _ = unsafe { write_file(c"/proc/self/setgroups", b"deny") };
    // SAFETY: as above.
    if !unsafe { write_file(c"/proc/self/gid_map", gid_map) } {
        return 2;
    }
    // SAFETY: as above.
    if !unsafe { write_file(c"/proc/self/uid_map", uid_map) } {
        return 3;
    }
    // SAFETY: the child is alone in its new user namespace, with every
    // capability there.
    if unsafe { libc::unshare(libc::CLONE_NEWPID | libc::CLONE_NEWNET) } != 0 {
        return 4;
    }
    // SAFETY: drops the child's own capabilities.
    if !unsafe { drop_capabilities() } {
        return 5;
    }
    // SAFETY: as for the first.
    if unsafe { libc::unshare(libc::CLONE_NEWUSER) } != 0 {
        return 6;
    }
    PASSED
}

/// Writes `bytes` to the file at `path` in one call.
///
/// # Safety
///
/// Async-signal-safe: callable in a forked child.
unsafe fn write_file(path: &CStr, bytes: &[u8]) -> bool {
    // SAFETY: `path` is a NUL-terminated string.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return false;
    }
    // SAFETY: `bytes` is valid for its length, and `fd` was just opened.
    let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
    // SAFETY: closes the descriptor opened above.
    unsafe { libc::close(fd) };
    usize::try_from(written).is_ok_and(|written| written == bytes.len())
}

/// Clears the calling thread's effective, permitted and inheritable
/// capabilities.
///
/// # Safety
///
/// Async-signal-safe: callable in a forked child.
unsafe fn drop_capabilities() -> bool {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    /// `_LINUX_CAPABILITY_VERSION_3`, whose sets take two of [`Data`].
    const VERSION_3: u32 = 0x2008_0522;
    let mut header = Header {
        version: VERSION_3,
        pid: 0,
    };
    let data = [Data {
        effective: 0,
        permitted: 0,
        inheritable: 0,
    }; 2];
    // SAFETY: capset reads a version 3 header and two data structs.
    unsafe { libc::syscall(libc::SYS_capset, &raw mut header, data.as_ptr()) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kernel_settings_explain_a_refusal_from_the_most_specific() {
        let root = tempfile::tempdir().unwrap();
        let write = |name: &str, value: &str| {
            let path = root.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, value).unwrap();
        };
        // A kernel with none of them: whatever refused, it wasn't these.
        assert_eq!(Settings::read_from(root.path()), Settings::default());
        assert_eq!(Settings::default().explain(), Unsandboxed::Refused);

        write("user/max_user_namespaces", "0\n");
        assert_eq!(
            Settings::read_from(root.path()).explain(),
            Unsandboxed::NoUserNamespaces
        );
        write("kernel/unprivileged_userns_clone", "0\n");
        assert_eq!(
            Settings::read_from(root.path()).explain(),
            Unsandboxed::UsernsCloneOff
        );
        // Ubuntu 24.04 allows clones in general and restricts them per
        // program.
        write("kernel/unprivileged_userns_clone", "1\n");
        write("user/max_user_namespaces", "63000\n");
        write("kernel/apparmor_restrict_unprivileged_userns", "1\n");
        assert_eq!(
            Settings::read_from(root.path()),
            Settings {
                apparmor_restrict: Some(1),
                userns_clone: Some(1),
                max_user_namespaces: Some(63000),
            }
        );
        assert_eq!(
            Settings::read_from(root.path()).explain(),
            Unsandboxed::AppArmor
        );
        write("kernel/apparmor_restrict_unprivileged_userns", "0\n");
        assert_eq!(
            Settings::read_from(root.path()).explain(),
            Unsandboxed::Refused
        );
    }

    #[test]
    fn the_probe_runs_and_reaps_its_child() {
        // Whether it passes depends on the machine; the pane host's test
        // checks that the host's answer matches what Chromium then does.
        namespaces_work().expect("the probe ran");
    }
}
