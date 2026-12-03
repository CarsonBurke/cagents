//! Wait for a relay's output peer to stop reading even when there is no reply.
#[cfg(target_os = "macos")]
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::{
    io,
    os::fd::{AsRawFd, BorrowedFd},
};

const HANGUP: libc::c_short = libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;

pub(super) struct OutputHangup {
    #[cfg(not(target_os = "macos"))]
    fd: libc::c_int,
    #[cfg(target_os = "macos")]
    queue: OwnedFd,
}

impl OutputHangup {
    // The relay keeps the output descriptor open for this watch's lifetime.
    pub(super) fn new(output: BorrowedFd<'_>) -> io::Result<Self> {
        #[cfg(not(target_os = "macos"))]
        {
            Ok(Self {
                fd: output.as_raw_fd(),
            })
        }
        #[cfg(target_os = "macos")]
        {
            // Darwin poll requires a requested event. Read-side EOF includes
            // a peer's SHUT_WR, and POLLOUT would wake continuously on an idle
            // stream. Observe write-side changes with an edge-triggered filter.
            // SAFETY: kqueue returns a new descriptor or -1.
            let queue = unsafe { libc::kqueue() };
            if queue < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: kqueue returned a fresh, owned descriptor.
            let queue = unsafe { OwnedFd::from_raw_fd(queue) };
            crate::descriptor::set_close_on_exec(queue.as_fd())?;
            let filter = libc::kevent {
                ident: output.as_raw_fd() as libc::uintptr_t,
                filter: libc::EVFILT_WRITE,
                flags: libc::EV_ADD | libc::EV_CLEAR,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            // SAFETY: the change list contains one initialized record and
            // there is no event list.
            if unsafe {
                libc::kevent(
                    queue.as_raw_fd(),
                    &filter,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            } < 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { queue })
        }
    }

    pub(super) fn descriptor(&self) -> libc::pollfd {
        #[cfg(not(target_os = "macos"))]
        let (fd, events) = (self.fd, 0);
        #[cfg(target_os = "macos")]
        let (fd, events) = (self.queue.as_raw_fd(), libc::POLLIN);
        libc::pollfd {
            fd,
            events,
            revents: 0,
        }
    }

    pub(super) fn closed(&self, revents: libc::c_short) -> io::Result<bool> {
        if revents & HANGUP != 0 {
            return Ok(true);
        }
        #[cfg(target_os = "macos")]
        if revents & libc::POLLIN != 0 {
            let mut event = std::mem::MaybeUninit::<libc::kevent>::uninit();
            let now = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            loop {
                // SAFETY: the queue is owned here, and the output record and
                // zero timeout are live for the call.
                let count = unsafe {
                    libc::kevent(
                        self.queue.as_raw_fd(),
                        std::ptr::null(),
                        0,
                        event.as_mut_ptr(),
                        1,
                        &now,
                    )
                };
                match count {
                    // SAFETY: kevent initialized the one returned record.
                    1 => {
                        return Ok(unsafe { event.assume_init() }.flags
                            & (libc::EV_EOF | libc::EV_ERROR)
                            != 0);
                    }
                    0 => break,
                    _ => {
                        let error = io::Error::last_os_error();
                        if error.kind() != io::ErrorKind::Interrupted {
                            return Err(error);
                        }
                    }
                }
            }
        }
        Ok(false)
    }
}
