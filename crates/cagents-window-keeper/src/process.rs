//! The programs behind the window as processes, and the signals the keeper gets.

use std::{
    io,
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{
            net::UnixStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    process::{Child, Command},
    ptr,
};

use cagents_os::window_words::{AFTER_CRASH, TRIED, VARIABLE};

use crate::{
    NO_KEEPER,
    course::{Ended, Start},
    wire,
    words::Words,
};

/// What tells a desktop where a window belongs that is about to open, once.
const LAUNCHED_BY: [&str; 2] = ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"];

pub(crate) struct Program {
    child: Child,
    /// Readable once it has ended.
    pidfd: OwnedFd,
    pub words: Words,
}

impl Program {
    /// Starts it with its end of a connection to the display and of the words. Returns the
    /// keeper's end of the first.
    pub fn start(start: &Start) -> io::Result<(Self, UnixStream)> {
        let (display, its_display) = UnixStream::pair()?;
        let (words, its_words) = UnixStream::pair()?;
        let mut command = command(start);
        command.env(
            VARIABLE,
            format!("{},{}", its_display.as_raw_fd(), its_words.as_raw_fd()),
        );
        let passed = [its_display.as_raw_fd(), its_words.as_raw_fd()];
        // SAFETY: only system calls that are allowed between fork and exec.
        unsafe {
            command.pre_exec(move || {
                hear_signals(false)?;
                passed.iter().try_for_each(|fd| {
                    wire::inherit(std::os::fd::BorrowedFd::borrow_raw(*fd), true)
                })
            });
        }
        let mut child = command.spawn()?;
        let pidfd = open_pidfd(child.id()).inspect_err(|_| {
            let _ = child.kill();
            let _ = child.wait();
        })?;
        let words = Words::new(words)?;
        Ok((
            Self {
                child,
                pidfd,
                words,
            },
            display,
        ))
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn end_fd(&self) -> RawFd {
        self.pidfd.as_raw_fd()
    }

    pub fn kill(&mut self) {
        let _ = self.child.kill();
    }

    pub fn signal(&self, signal: i32) {
        // SAFETY: the pidfd is of the child, whatever became of its number.
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.pidfd.as_raw_fd(),
                signal,
                ptr::null::<libc::siginfo_t>(),
                0,
            );
        }
    }

    pub fn ended(&mut self) -> Option<Ended> {
        let status = self.child.try_wait().ok()??;
        Some(match (status.code(), status.signal()) {
            (Some(status), _) => Ended {
                status,
                signal: None,
                meant: status == 0,
            },
            (None, signal) => {
                let number = signal.unwrap_or_default();
                Ended {
                    status: 128 + number,
                    signal,
                    meant: matches!(number, libc::SIGTERM | libc::SIGINT | libc::SIGHUP),
                }
            }
        })
    }
}

fn open_pidfd(pid: u32) -> io::Result<OwnedFd> {
    // SAFETY: makes a new descriptor, which closes on exec.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: it's new and nobody else has it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

/// The signals that ask a program to end. One from the terminal reaches every program there
/// by itself, so the keeper only passes on the other two.
const ENDING: [i32; 3] = [libc::SIGTERM, libc::SIGHUP, libc::SIGINT];

fn ending_signals() -> libc::sigset_t {
    // SAFETY: an empty set is made before it is used, and the numbers are valid.
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&raw mut set);
        for signal in ENDING {
            libc::sigaddset(&raw mut set, signal);
        }
        set
    }
}

/// Whether these signals are read from `signals()` instead of ending this process.
pub(crate) fn hear_signals(read: bool) -> io::Result<()> {
    let how = if read {
        libc::SIG_BLOCK
    } else {
        libc::SIG_UNBLOCK
    };
    let set = ending_signals();
    // SAFETY: changes only this thread's mask; there is one thread.
    match unsafe { libc::pthread_sigmask(how, &raw const set, ptr::null_mut()) } {
        0 => Ok(()),
        error => Err(io::Error::from_raw_os_error(error)),
    }
}

pub(crate) struct Signals(OwnedFd);

impl Signals {
    pub fn new() -> io::Result<Self> {
        // Where the end of a child is ignored, which a program inherits, nobody learns of it.
        // SAFETY: no handler, only what happens anyway.
        unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
        hear_signals(true)?;
        let set = ending_signals();
        // SAFETY: makes a new descriptor nobody else has.
        let fd =
            unsafe { libc::signalfd(-1, &raw const set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: as above.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }

    pub fn next(&self) -> Option<i32> {
        // SAFETY: plain data, filled by the read below.
        let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
        let size = size_of_val(&info);
        // SAFETY: reads at most as much as `info` has room for.
        let read = unsafe { libc::read(self.0.as_raw_fd(), (&raw mut info).cast(), size) };
        (read == size as isize).then_some(info.ssi_signo as i32)
    }
}

/// Waits until one of these can be read (or written, where asked), or for the time. A
/// descriptor whose other end is gone counts as both.
pub(crate) fn wait(on: &[(RawFd, bool, bool)], timeout: Option<std::time::Duration>) {
    let mut fds: Vec<libc::pollfd> = on
        .iter()
        .filter(|(_, read, write)| *read || *write)
        .map(|&(fd, read, write)| libc::pollfd {
            fd,
            events: if read { libc::POLLIN } else { 0 } | if write { libc::POLLOUT } else { 0 },
            revents: 0,
        })
        .collect();
    let timeout = timeout.map_or(-1, |time| time.as_micros().div_ceil(1000) as i32);
    // SAFETY: `fds` has as many entries as said. Whatever ends the wait, everything is looked
    // at anew.
    unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
}

/// Becomes the program, without a keeper. Returns only if that fails.
pub(crate) fn become_program(start: &Start) -> io::Error {
    let _ = hear_signals(false);
    command(start)
        .env_remove(VARIABLE)
        .env(NO_KEEPER, "1")
        .exec()
}

fn command(start: &Start) -> Command {
    let mut command = Command::new(&start.program);
    command.args(&start.arguments);
    for (name, value) in [(TRIED, &start.tried), (AFTER_CRASH, &start.crashed)] {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    command
}

/// The descriptors this process was started with, besides the usual three.
pub(crate) fn inherited() -> Vec<RawFd> {
    let Ok(open) = std::fs::read_dir("/proc/self/fd") else {
        return Vec::new();
    };
    open.filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        // SAFETY: only looks at a number. What was opened here would close at the start of a
        // program.
        .filter(|fd| *fd > 2 && unsafe { libc::fcntl(*fd, libc::F_GETFD) } == 0)
        .collect()
}

/// Whoever waits for the end of the program that was started first waits for nobody else.
///
/// # Safety
///
/// This process has no other thread, and `inherited` belongs to nobody.
pub(crate) unsafe fn forget_the_start(once: &[&str], inherited: Vec<RawFd>) {
    for name in once.iter().chain(&LAUNCHED_BY) {
        // SAFETY: nobody else reads the environment.
        unsafe { std::env::remove_var(name) };
    }
    for fd in inherited {
        // SAFETY: the caller's promise.
        unsafe { libc::close(fd) };
    }
}

/// Ends a process that isn't there to be asked, and waits until it's gone.
pub(crate) fn end_now(pid: u32) {
    // SAFETY: plain data, and only looked at. Fails for what isn't a child any more, whose
    // number may be somebody else's by now.
    let child = unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let how = libc::WEXITED | libc::WNOWAIT | libc::WNOHANG;
        libc::waitid(libc::P_PID, pid, &raw mut info, how) == 0
    };
    let Some(pidfd) = child.then(|| open_pidfd(pid).ok()).flatten() else {
        return;
    };
    // SAFETY: the pidfd is of a child nobody has waited for, so of no other process.
    unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_fd().as_raw_fd(),
            libc::SIGKILL,
            ptr::null::<libc::siginfo_t>(),
            0,
        );
    }
    wait(
        &[(pidfd.as_raw_fd(), true, false)],
        Some(std::time::Duration::from_secs(1)),
    );
}
