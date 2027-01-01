//! Interrupting or terminating the CLI must also cancel its detached update.
use super::*;
use std::{
    os::unix::net::UnixStream,
    sync::{OnceLock, atomic::AtomicI32},
};

static REQUESTED: AtomicBool = AtomicBool::new(false);
static WAKE: OnceLock<(UnixStream, UnixStream)> = OnceLock::new();
static WAKE_WRITER: AtomicI32 = AtomicI32::new(-1);

extern "C" fn interrupt(_: libc::c_int) {
    REQUESTED.store(true, Ordering::Release);
    let writer = WAKE_WRITER.load(Ordering::Relaxed);
    if writer >= 0 {
        // The process-lifetime socket stays open and nonblocking. A full
        // buffer already contains a wake; write is async-signal-safe.
        let saved = errno::errno();
        unsafe { libc::write(writer, b"i".as_ptr().cast(), 1) };
        errno::set_errno(saved);
    }
}

pub(super) fn wake_fd() -> i32 {
    WAKE.get().map_or(-1, |(reader, _)| reader.as_raw_fd())
}

pub(super) fn drain_wake() {
    if let Some((reader, _)) = WAKE.get() {
        let mut reader = reader;
        let mut bytes = [0; 64];
        while reader.read(&mut bytes).is_ok_and(|count| count > 0) {}
    }
}

pub(super) struct Interrupt {
    previous_int: libc::sigaction,
    previous_term: libc::sigaction,
}

impl Interrupt {
    pub(super) fn install() -> io::Result<Self> {
        if WAKE.get().is_none() {
            let (reader, writer) = UnixStream::pair()?;
            reader.set_nonblocking(true)?;
            writer.set_nonblocking(true)?;
            let _ = WAKE.set((reader, writer));
        }
        WAKE_WRITER.store(WAKE.get().unwrap().1.as_raw_fd(), Ordering::Relaxed);
        REQUESTED.store(false, Ordering::Relaxed);
        drain_wake();
        // SAFETY: initialized sigactions. The handler touches lock-free
        // atomics and writes to the process's nonblocking wake.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            let mut previous_int = std::mem::zeroed();
            let mut previous_term = std::mem::zeroed();
            libc::sigemptyset(&mut action.sa_mask);
            action.sa_sigaction = interrupt as *const () as usize;
            if libc::sigaction(libc::SIGINT, &action, &mut previous_int) == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::sigaction(libc::SIGTERM, &action, &mut previous_term) == -1 {
                let error = io::Error::last_os_error();
                libc::sigaction(libc::SIGINT, &previous_int, std::ptr::null_mut());
                return Err(error);
            }
            Ok(Self {
                previous_int,
                previous_term,
            })
        }
    }
}

impl Drop for Interrupt {
    fn drop(&mut self) {
        // SAFETY: restore the exact dispositions saved by install.
        unsafe {
            libc::sigaction(libc::SIGTERM, &self.previous_term, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &self.previous_int, std::ptr::null_mut());
        }
    }
}

pub(super) fn requested() -> bool {
    REQUESTED.load(Ordering::Acquire)
}

/// Read only available bytes instead of stdio, which can retry an interrupted
/// read indefinitely. Avoid buffering past the newline so a pasted second
/// answer remains visible to poll on the next prompt.
pub(super) fn read_line(answer: &mut String) -> io::Result<usize> {
    read_line_with(answer, |input| {
        Ok(
            progress::TerminalChanges::wait_with_input(None, Some(input), None)
                == progress::TerminalWake::Input,
        )
    })
}

/// Standard input as a description of our own.
///
/// Reopen instead of dup: O_NONBLOCK on a duplicate would also change the
/// parent shell's shared stdin description. An owned description prevents
/// a terminal SIGINT input flush between poll and read from blocking us.
#[cfg(target_os = "linux")]
fn own_input() -> io::Result<std::fs::File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open("/proc/self/fd/0")
}

/// Standard input as a description of our own, where one can be had.
///
/// Darwin's `/dev/fd/0` duplicates the shell's description rather than
/// opening a new one, so a terminal is reopened by the name `ttyname` gives
/// it, as Linux reopens `/proc/self/fd/0`. Other input, such as a pipe, has
/// no name to reopen. It is duplicated and left blocking, so the shell's
/// description keeps its flags; it is read only once poll reports it ready,
/// which a pipe or file then honours without blocking, and only a terminal
/// can flush input between the two.
#[cfg(target_os = "macos")]
fn own_input() -> io::Result<std::fs::File> {
    use std::os::{fd::FromRawFd, unix::fs::MetadataExt};
    // SAFETY: isatty only inspects the descriptor.
    if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        // SAFETY: F_DUPFD_CLOEXEC returns a new descriptor this function owns.
        let duplicate = unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_DUPFD_CLOEXEC, 3) };
        if duplicate < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the descriptor was just created and nothing else owns it.
        return Ok(unsafe { std::fs::File::from_raw_fd(duplicate) });
    }
    let (name, device) = input_terminal()?;
    let input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOCTTY)
        .open(name)?;
    // The name must still be our terminal, not a device that took it since.
    if input.metadata()?.rdev() != device as u64 {
        return Err(io::Error::other(
            "standard input's terminal changed while it was reopened",
        ));
    }
    Ok(input)
}

/// The name and device of the terminal that is standard input.
///
/// An installer that came through a pipe hands over `/dev/tty`. Darwin's poll
/// refuses that one, so waiting there for an answer would return at once, over
/// and over. The terminal it stands for has a name of its own, which poll
/// accepts.
#[cfg(target_os = "macos")]
fn input_terminal() -> io::Result<(PathBuf, libc::dev_t)> {
    use std::{ffi::CStr, os::unix::ffi::OsStrExt};
    let mut name = [0 as libc::c_char; libc::PATH_MAX as usize];
    // SAFETY: the buffer is writable for its whole length.
    let status = unsafe { libc::ttyname_r(libc::STDIN_FILENO, name.as_mut_ptr(), name.len()) };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status));
    }
    // SAFETY: a successful ttyname_r NUL-terminated the name in the buffer.
    let name = unsafe { CStr::from_ptr(name.as_ptr()) };
    if name == c"/dev/tty"
        && let Ok(device) = crate::pinned_process::controlling_terminal()
    {
        // SAFETY: devname takes scalars and answers null or a NUL-terminated
        // name, which only the one prompt that reads standard input asks for.
        let name = unsafe {
            let name = libc::devname(device, libc::S_IFCHR);
            (!name.is_null()).then(|| CStr::from_ptr(name))
        };
        if let Some(name) = name {
            let name = Path::new("/dev").join(std::ffi::OsStr::from_bytes(name.to_bytes()));
            return Ok((name, device));
        }
    }
    let mut stdin = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fstat writes a whole stat into the buffer when it succeeds.
    if unsafe { libc::fstat(libc::STDIN_FILENO, stdin.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstat succeeded, so the stat is initialized.
    let stdin = unsafe { stdin.assume_init() };
    let name = PathBuf::from(std::ffi::OsStr::from_bytes(name.to_bytes()));
    Ok((name, stdin.st_rdev))
}

pub(super) fn read_line_with(
    answer: &mut String,
    mut input_ready: impl FnMut(i32) -> io::Result<bool>,
) -> io::Result<usize> {
    let mut input = own_input()?;
    let mut bytes = Vec::new();
    loop {
        if requested() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Update cancellation requested",
            ));
        }
        if input_ready(input.as_raw_fd())? && !requested() {
            let mut byte = [0u8];
            match input.read(&mut byte) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
                Ok(read) => {
                    if read > 0 {
                        bytes.push(byte[0]);
                    }
                    if read == 0 || byte[0] == b'\n' {
                        answer.push_str(
                            std::str::from_utf8(&bytes).map_err(|error| {
                                io::Error::new(io::ErrorKind::InvalidData, error)
                            })?,
                        );
                        return Ok(bytes.len());
                    }
                }
            }
        }
    }
}

/// A line typed for a retired prompt must not become an answer to the
/// next preview, including a pending newline after a partially read line.
pub(super) fn discard_terminal_input(input: i32) -> io::Result<()> {
    // SAFETY: the caller retains the open stdin description.
    if unsafe { libc::isatty(input) } != 1 {
        return Ok(());
    }
    loop {
        // SAFETY: the fd stays open and refers to a terminal.
        if unsafe { libc::tcflush(input, libc::TCIFLUSH) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted || requested() {
            return Err(error);
        }
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    #[test]
    fn retiring_a_terminal_prompt_discards_a_queued_old_answer() {
        use std::os::fd::FromRawFd;

        let (mut master, mut slave) = (-1, -1);
        // SAFETY: writable descriptors and optional defaults for the private PTY.
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    // Darwin declares these `*mut`; a `*mut` also coerces to
                    // the `*const` Linux declares.
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        // SAFETY: successful openpty returned two new owned descriptors.
        let mut master = unsafe { File::from_raw_fd(master) };
        let slave = unsafe { File::from_raw_fd(slave) };
        let fd = slave.as_raw_fd();
        let deadline = || Instant::now() + Duration::from_secs(1);
        let wait = || progress::TerminalChanges::wait_with_input(None, Some(fd), Some(deadline()));

        master.write_all(b"y\n").unwrap();
        assert_eq!(wait(), progress::TerminalWake::Input);
        discard_terminal_input(fd).unwrap();
        assert_eq!(
            progress::TerminalChanges::wait_with_input(None, Some(fd), Some(Instant::now())),
            progress::TerminalWake::Deadline
        );
        master.write_all(b"n\n").unwrap();
        assert_eq!(wait(), progress::TerminalWake::Input);
        let mut line = String::new();
        (&slave).take(2).read_to_string(&mut line).unwrap();
        assert_eq!(line, "n\n");
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "self-update is Linux-only: it relies on memfd seals and /proc"
    )]
    fn interrupt_signals_cancel_review_without_waiting_for_stdin() {
        const CHILD: &str = "CAGENTS_TEST_UPDATE_INTERRUPT";
        if let Some(ready) = std::env::var_os(CHILD) {
            // Different prior actions make restoring the wrong signal's saved
            // disposition observable, without changing the parent test process.
            let prior_actions = [libc::SIGINT, libc::SIGTERM].map(|signal| unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaddset(&mut action.sa_mask, libc::SIGUSR1);
                action.sa_sigaction = if signal == libc::SIGINT {
                    libc::SIG_IGN
                } else {
                    interrupt as *const () as usize
                };
                action.sa_flags = libc::SA_RESTART;
                assert_eq!(libc::sigaction(signal, &action, std::ptr::null_mut()), 0);
                // Query the kernel representation, which may add flags.
                assert_eq!(libc::sigaction(signal, std::ptr::null(), &mut action), 0);
                (signal, action)
            });
            let interrupt = Interrupt::install().unwrap();
            let cancellation = CancellationToken::for_terminal();
            let stdin_flags = unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_GETFL) };
            fs::write(ready, b"ready").unwrap();
            let error = read_line(&mut String::new()).unwrap_err();
            assert_eq!(
                unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_GETFL) },
                stdin_flags
            );
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            assert!(requested());
            assert!(
                cancellation.cancelled(),
                "terminal discovery must honor cancellation signals too"
            );
            assert!(
                !CancellationToken::new().cancelled(),
                "unrelated jobs have their own cancellation"
            );
            drop(interrupt);
            for (signal, previous) in prior_actions {
                let restored = unsafe {
                    let mut action: libc::sigaction = std::mem::zeroed();
                    assert_eq!(libc::sigaction(signal, std::ptr::null(), &mut action), 0);
                    action
                };
                assert_eq!(restored.sa_sigaction, previous.sa_sigaction);
                assert_eq!(restored.sa_flags, previous.sa_flags);
                for masked in [libc::SIGINT, libc::SIGTERM, libc::SIGUSR1] {
                    assert_eq!(
                        unsafe { libc::sigismember(&restored.sa_mask, masked) },
                        unsafe { libc::sigismember(&previous.sa_mask, masked) }
                    );
                }
            }
            return;
        }
        struct Child(std::process::Child);
        impl Drop for Child {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        for signal in [libc::SIGINT, libc::SIGTERM] {
            let directory = tempfile::tempdir().unwrap();
            let ready = directory.path().join("ready");
            let mut fixture = Child(Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "update::cancellation::tests::interrupt_signals_cancel_review_without_waiting_for_stdin",
                    "--nocapture",
                ])
                .env(CHILD, &ready)
                .stdin(Stdio::piped())
                .spawn()
                .unwrap());
            let child = &mut fixture.0;
            crate::test_timing::eventually("child to install cancellation handlers", || {
                if let Some(status) = child.try_wait().unwrap() {
                    panic!("child exited before installing cancellation handlers: {status}");
                }
                ready.exists()
            });
            // Only this private child receives the signal. Its stdin remains
            // open and empty throughout the test.
            assert_eq!(unsafe { libc::kill(child.id() as i32, signal) }, 0);
            let status = crate::test_timing::wait_for(
                &format!("signal {signal} to interrupt the empty stdin wait"),
                || child.try_wait().unwrap(),
            );
            assert!(status.success(), "signal {signal}: {status}");
        }
    }
}
