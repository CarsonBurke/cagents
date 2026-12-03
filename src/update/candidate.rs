//! Probe the executable that will actually be installed, from verified bytes.
use super::*;

#[cfg(any(test, feature = "update-worker"))]
mod staging;
#[cfg(any(test, feature = "update-worker"))]
pub(super) use staging::{Staged, archive_binary};

pub(super) fn inherit(command: &mut Command, fd: i32) {
    // SAFETY: the caller keeps the File alive through spawn; only an
    // async-signal-safe descriptor operation executes in the child.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}
