//! Run a child on its caller's thread, with one readiness wait for all I/O.

use super::*;
use std::{fs::File, process::Child};

const IO_TURN_BYTES: usize = 256 * 1024;

/// The caller is the only reaper. Retain the original pidfd and the unreaped
/// leader until the final possible group signal, including output-limit cleanup.
struct PolledChild {
    child: Option<Child>,
    identity: Option<OwnedFd>,
    group: u32,
    owned: bool,
}

impl PolledChild {
    fn new(child: Child, identity: OwnedFd) -> Self {
        Self {
            group: child.id(),
            child: Some(child),
            identity: Some(identity),
            owned: true,
        }
    }

    fn observe(&mut self) -> io::Result<Option<ExitStatus>> {
        let result = observe_child_exit(
            self.identity.as_ref().expect("original child identity"),
            self.group,
            true,
        );
        if result.is_err() {
            self.owned = false;
        }
        result
    }

    fn signal(&mut self, signal: i32) -> bool {
        if !self.owned || self.observe().is_err() {
            return false;
        }
        signal_process_group(self.group, signal);
        true
    }

    fn descriptor(&self) -> i32 {
        if self.owned {
            self.identity
                .as_ref()
                .expect("original child identity")
                .as_raw_fd()
        } else {
            -1
        }
    }

    fn finish(&mut self, observed_exit: bool) -> Option<String> {
        let child = self.child.take().expect("owned child");
        let identity = self.identity.take().expect("original child identity");
        self.owned = false;
        if observed_exit {
            // An observed WNOWAIT exit cannot block here. Numeric PID reuse is
            // impossible until this final reap, and no further group signal runs.
            match child_exit_status(&identity, self.group, libc::WEXITED | libc::WNOHANG) {
                Ok(Some(_)) => None,
                Ok(None) => {
                    let mut waiter = GroupWaiter::new(child, Ok(identity));
                    waiter.finish(false);
                    Some("final child reap returned no status".into())
                }
                Err(error) => Some(format!("final child reap failed: {error}")),
            }
        } else {
            // SIGKILL cannot immediately reap an uninterruptible kernel task.
            // Only this exceptional cleanup retains one waiter, rather than
            // parking the calling service or leaking a future zombie.
            let mut waiter = GroupWaiter::new(child, Ok(identity));
            waiter.finish(false);
            None
        }
    }
}

impl Drop for PolledChild {
    fn drop(&mut self) {
        if self.child.is_some() {
            self.signal(SIGKILL);
            self.finish(false);
        }
    }
}

struct PipeCapture<'a, R> {
    pipe: Option<R>,
    captured: PipeRead,
    /// Takes the output instead of `captured`, and never exceeds its limit.
    ends: Option<output::Ends>,
    /// Optional streaming callback; when present, chunks are passed directly
    /// without buffering into `captured.output`.
    on_chunk: Option<&'a mut dyn FnMut(&[u8]) -> StreamControl>,
    streamed_bytes: usize,
    stopped_early: bool,
    error: Option<String>,
    limit: usize,
}

impl<'a, R: Read + AsFd> PipeCapture<'a, R> {
    fn new(pipe: R, limit: usize, keeps_ends: bool) -> Self {
        Self {
            pipe: Some(pipe),
            captured: PipeRead {
                output: Vec::with_capacity(limit.min(8192)),
                limit_exceeded: false,
            },
            ends: keeps_ends.then(|| output::Ends::new(limit)),
            on_chunk: None,
            streamed_bytes: 0,
            stopped_early: false,
            error: None,
            limit,
        }
    }

    fn streaming(
        pipe: R,
        limit: usize,
        on_chunk: &'a mut dyn FnMut(&[u8]) -> StreamControl,
    ) -> Self {
        Self {
            pipe: Some(pipe),
            captured: PipeRead {
                output: Vec::new(),
                limit_exceeded: false,
            },
            ends: None,
            on_chunk: Some(on_chunk),
            streamed_bytes: 0,
            stopped_early: false,
            error: None,
            limit,
        }
    }

    fn finish(self) -> PipeRead {
        match self.ends {
            Some(ends) => PipeRead {
                output: ends.into_bytes(),
                limit_exceeded: false,
            },
            None => self.captured,
        }
    }

    fn descriptor(&self) -> i32 {
        self.pipe
            .as_ref()
            .map_or(-1, |pipe| pipe.as_fd().as_raw_fd())
    }

    fn drain_ready(&mut self) {
        let Some(pipe) = self.pipe.as_mut() else {
            return;
        };
        let mut buffer = [0_u8; 8192];
        let mut drained = 0;
        while drained < IO_TURN_BYTES {
            match pipe.read(&mut buffer) {
                Ok(0) => {
                    self.pipe.take();
                    break;
                }
                Ok(read) => {
                    drained += read;
                    if let Some(on_chunk) = self.on_chunk.as_deref_mut() {
                        let next = self.streamed_bytes.saturating_add(read);
                        if next > self.limit {
                            self.captured.limit_exceeded = true;
                            self.pipe.take();
                            break;
                        }
                        self.streamed_bytes = next;
                        if on_chunk(&buffer[..read]) == StreamControl::Stop {
                            self.stopped_early = true;
                            self.pipe.take();
                            break;
                        }
                        continue;
                    }
                    if let Some(ends) = &mut self.ends {
                        ends.push(&buffer[..read]);
                        continue;
                    }
                    let remaining = self.limit.saturating_sub(self.captured.output.len());
                    self.captured
                        .output
                        .extend_from_slice(&buffer[..read.min(remaining)]);
                    if read > remaining {
                        self.captured.limit_exceeded = true;
                        self.pipe.take();
                        break;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => {
                    self.error = Some(error.to_string());
                    self.pipe.take();
                    break;
                }
            }
        }
    }
}

/// Goes on reading what a process the command left running prints, and drops
/// it. Closing its output would end that process at the next line it prints.
fn discard_rest(pipe: OwnedFd) {
    // SAFETY: the descriptor is owned here and stays open for both calls.
    let blocking = unsafe {
        let flags = libc::fcntl(pipe.as_raw_fd(), libc::F_GETFL);
        flags >= 0 && libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) >= 0
    };
    if !blocking {
        return;
    }
    // Without a thread the output closes, as it would have.
    let _ = thread::Builder::new()
        .name("output-discard".into())
        .spawn(move || io::copy(&mut File::from(pipe), &mut io::sink()));
}

fn write_ready(stdin: &mut Option<File>, bytes: &[u8], written: &mut usize) -> Option<io::Error> {
    let pipe = stdin.as_mut()?;
    let end = bytes.len().min(written.saturating_add(IO_TURN_BYTES));
    while *written < end {
        match pipe.write(&bytes[*written..end]) {
            Ok(0) => {
                stdin.take();
                return Some(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write whole input",
                ));
            }
            Ok(count) => *written += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return None,
            Err(error) => {
                stdin.take();
                return Some(error);
            }
        }
    }
    if *written == bytes.len() {
        let error = pipe.flush().err();
        stdin.take();
        return error;
    }
    None
}

fn timeout_milliseconds(deadline: Option<Instant>, now: Instant) -> i32 {
    deadline.map_or(-1, |deadline| {
        let remaining = deadline.saturating_duration_since(now);
        let millis = remaining.as_millis() + u128::from(remaining.subsec_nanos() % 1_000_000 != 0);
        millis.min(i32::MAX as u128) as i32
    })
}

/// A just-written executable may be held open for writing by another thread's
/// fork until its child execs. Retry with the same bounded policy as
/// `account::probe::Group::spawn` while that executable is briefly busy.
fn spawn_unless_busy(spec: &CommandSpec, cancellation: &CancellationToken) -> io::Result<Child> {
    let mut delay = Duration::from_millis(10);
    loop {
        match spec.to_command().spawn() {
            Ok(child) => return Ok(child),
            Err(error)
                if error.kind() == io::ErrorKind::ExecutableFileBusy
                    && delay <= Duration::from_millis(160) =>
            {
                if cancellation.is_cancelled() {
                    return Err(error);
                }
                thread::sleep(delay);
                if cancellation.is_cancelled() {
                    return Err(error);
                }
                delay *= 2;
            }
            Err(error) => return Err(error),
        }
    }
}

pub(super) fn execute(
    spec: &CommandSpec,
    cancellation: &CancellationToken,
    output_peer: Option<&OutputHangup>,
) -> Result<ProcessOutput, ProcessFailure> {
    execute_inner(spec, cancellation, output_peer, None).map(|streamed| streamed.output)
}

pub(super) fn execute_streaming(
    spec: &CommandSpec,
    cancellation: &CancellationToken,
    output_peer: Option<&OutputHangup>,
    on_stdout: &mut dyn FnMut(&[u8]) -> StreamControl,
) -> Result<StreamedProcessOutput, ProcessFailure> {
    execute_inner(spec, cancellation, output_peer, Some(on_stdout))
}

fn execute_inner(
    spec: &CommandSpec,
    cancellation: &CancellationToken,
    output_peer: Option<&OutputHangup>,
    on_stdout: Option<&mut dyn FnMut(&[u8]) -> StreamControl>,
) -> Result<StreamedProcessOutput, ProcessFailure> {
    let mut child = spawn_unless_busy(spec, cancellation).map_err(|error| {
        process_failure(spec, ProcessFailureKind::Spawn, &error.to_string(), false)
    })?;
    let identity = child_identity(&child);
    let setup = (|| {
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("stdout pipe was unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("stderr pipe was unavailable"))?;
        let stdin = child.stdin.take();
        if spec.pipes_stdin() && stdin.is_none() {
            return Err(io::Error::other("stdin pipe was unavailable"));
        }
        set_nonblocking(stdout.as_fd())?;
        set_nonblocking(stderr.as_fd())?;
        if let Some(stdin) = &stdin {
            set_nonblocking(stdin.as_fd())?;
        }
        Ok::<_, io::Error>((
            stdout,
            stderr,
            stdin.map(|pipe| File::from(OwnedFd::from(pipe))),
            crate::descriptor::wake()?,
        ))
    })();
    let (stdout, stderr, mut stdin, wake) = match setup {
        Ok(pipes) => pipes,
        Err(error) => {
            terminate_process_tree(child, identity);
            return Err(process_failure(
                spec,
                ProcessFailureKind::Io,
                &error.to_string(),
                true,
            ));
        }
    };
    let identity = match identity {
        Ok(identity) => identity,
        Err(error) => {
            let message = format!("child identity was unavailable: {error}");
            terminate_process_tree(child, Err(error));
            return Err(process_failure(
                spec,
                ProcessFailureKind::Io,
                &message,
                true,
            ));
        }
    };
    let mut child = PolledChild::new(child, identity);
    let _registration =
        cancellation.register_notifier(CancellationNotifier::Descriptor(Arc::clone(&wake.notify)));
    let mut stdout = match on_stdout {
        Some(on_chunk) => PipeCapture::streaming(stdout, spec.stdout_limit, on_chunk),
        None => PipeCapture::new(stdout, spec.stdout_limit, spec.keeps_output_ends),
    };
    let mut stderr = PipeCapture::new(stderr, spec.stderr_limit, spec.keeps_output_ends);
    let input = spec.stdin.as_deref().unwrap_or_default();
    let mut checkout_input = spec.checkout_input.as_ref();
    let mut written = 0;
    if input.is_empty() {
        stdin.take();
    }
    let mut deadline = spec.timeout.map(|timeout| Instant::now() + timeout);
    let mut terminal_kind = None;
    let mut term_deadline = None;
    let mut cleanup_deadline = None;
    let mut termination_started = false;
    let mut status = None;
    let mut stdin_error = None;
    let mut wait_error = None;
    loop {
        let now = Instant::now();
        // What a hook left in the background can hold the output open for as
        // long as it lives. The command itself is over, so it can't be late.
        if spec.keeps_output_ends && status.is_some() && !termination_started {
            deadline = None;
            cleanup_deadline.get_or_insert(now + LINGERING_OUTPUT);
        }
        if terminal_kind.is_none() {
            terminal_kind = if cancellation.is_cancelled() {
                Some(ProcessFailureKind::Cancelled)
            } else if stdout.captured.limit_exceeded || stderr.captured.limit_exceeded {
                Some(ProcessFailureKind::OutputLimit)
            } else if !stdout.stopped_early && deadline.is_some_and(|deadline| now >= deadline) {
                Some(ProcessFailureKind::TimedOut)
            } else {
                None
            };
        }
        if terminal_kind.is_none()
            && status.is_none()
            && let Some(input) = checkout_input
        {
            match input.open_writer(child.group) {
                Ok(Some(writer)) => {
                    stdin = Some(writer);
                    checkout_input = None;
                }
                Ok(None) => {}
                Err(error) => {
                    wait_error = Some(error.to_string());
                    terminal_kind = Some(ProcessFailureKind::Io);
                }
            }
        }
        if (terminal_kind.is_some() || stdout.stopped_early) && !termination_started {
            termination_started = true;
            // Stop feeding a cancelled or consumer-stopped command. Pipe reads
            // still drain during termination, so a TERM handler cannot deadlock
            // on its diagnostics.
            stdin.take();
            if child.signal(SIGTERM) {
                term_deadline = Some(now + spec.termination_grace);
            } else {
                cleanup_deadline = Some(now + CLEANUP_GRACE);
            }
        }
        if term_deadline.is_some_and(|deadline| now >= deadline || status.is_some()) {
            child.signal(SIGKILL);
            term_deadline = None;
            cleanup_deadline = Some(now + CLEANUP_GRACE);
        }
        if status.is_some()
            && stdout.pipe.is_none()
            && stderr.pipe.is_none()
            && stdin.is_none()
            && term_deadline.is_none()
        {
            break;
        }
        if cleanup_deadline.is_some_and(|deadline| now >= deadline) {
            break;
        }
        let descriptor = |fd, events| libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let mut watched = [
            descriptor(stdout.descriptor(), libc::POLLIN),
            descriptor(stderr.descriptor(), libc::POLLIN),
            descriptor(stdin.as_ref().map_or(-1, AsRawFd::as_raw_fd), libc::POLLOUT),
            descriptor(
                if status.is_none() {
                    child.descriptor()
                } else {
                    -1
                },
                libc::POLLIN,
            ),
            descriptor(
                if terminal_kind.is_none() {
                    wake.watch.as_raw_fd()
                } else {
                    -1
                },
                libc::POLLIN,
            ),
            output_peer
                .filter(|_| terminal_kind.is_none())
                .map_or_else(|| descriptor(-1, 0), OutputHangup::descriptor),
        ];
        let next_deadline = if termination_started {
            term_deadline.or(cleanup_deadline)
        } else {
            deadline.into_iter().chain(cleanup_deadline).min()
        };
        let next_deadline = if checkout_input.is_some() && !termination_started && status.is_none()
        {
            // A FIFO reports no event before its writer opens. Retry only the
            // startup handshake, with normal exit and cancellation wakeups.
            let retry = now + Duration::from_millis(10);
            Some(next_deadline.map_or(retry, |deadline| deadline.min(retry)))
        } else {
            next_deadline
        };
        // SAFETY: all descriptors remain valid throughout this call. -1
        // disables completed streams; readiness uses no timer when unbounded.
        let ready = unsafe {
            libc::poll(
                watched.as_mut_ptr(),
                watched.len() as libc::nfds_t,
                timeout_milliseconds(next_deadline, Instant::now()),
            )
        };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            wait_error = Some(format!("process readiness wait failed: {error}"));
            terminal_kind.get_or_insert(ProcessFailureKind::Io);
            child.signal(SIGKILL);
            break;
        }
        if let Some(peer) = output_peer
            && watched[5].revents != 0
        {
            match peer.closed(watched[5].revents) {
                Ok(true) => terminal_kind = Some(ProcessFailureKind::Cancelled),
                Ok(false) => {}
                Err(error) => {
                    wait_error = Some(format!("could not check the process reply peer: {error}"));
                    terminal_kind = Some(ProcessFailureKind::Io);
                }
            }
        }
        // Bound work on each stream so an always-readable stdout cannot starve
        // stderr, input, cancellation or a command's deadline.
        if watched[0].revents != 0 {
            stdout.drain_ready();
        }
        if watched[1].revents != 0 {
            stderr.drain_ready();
        }
        if watched[2].revents != 0 {
            stdin_error = write_ready(&mut stdin, input, &mut written).or(stdin_error);
        }
        if watched[3].revents != 0 {
            match child.observe() {
                Ok(exit) => status = exit,
                Err(error) => {
                    wait_error = Some(error.to_string());
                    terminal_kind.get_or_insert(ProcessFailureKind::Io);
                }
            }
        }
    }
    if let Some(error) = child.finish(status.is_some()) {
        wait_error = Some(error);
        terminal_kind.get_or_insert(ProcessFailureKind::Io);
    }
    let pipe_error = match (stdout.error.take(), stderr.error.take()) {
        (Some(out), Some(err)) => Some(format!("stdout: {out}; stderr: {err}")),
        (Some(error), None) => Some(format!("stdout: {error}")),
        (None, Some(error)) => Some(format!("stderr: {error}")),
        (None, None) => None,
    };
    if terminal_kind.is_none() {
        let open = [
            stdout.pipe.take().map(OwnedFd::from),
            stderr.pipe.take().map(OwnedFd::from),
        ];
        open.into_iter().flatten().for_each(discard_rest);
    }
    let stopped_early = stdout.stopped_early;
    let stdout_read = stdout.finish();
    let stderr_read = stderr.finish();
    if let Some(kind) = terminal_kind {
        let message = match kind {
            ProcessFailureKind::Cancelled => "operation was cancelled".into(),
            ProcessFailureKind::TimedOut => format!(
                "operation timed out after {:?}",
                spec.timeout.expect("timeout deadline")
            ),
            ProcessFailureKind::OutputLimit => output_limit_message(
                stdout_read.limit_exceeded,
                spec.stdout_limit,
                stderr_read.limit_exceeded,
                spec.stderr_limit,
            ),
            ProcessFailureKind::Io => match (wait_error, pipe_error) {
                (Some(wait), Some(pipe)) => format!("{wait}; {pipe}"),
                (Some(error), None) | (None, Some(error)) => error,
                (None, None) => "process wait failed".into(),
            },
            _ => unreachable!(),
        };
        return Err(started_failure(
            spec,
            kind,
            status.as_ref(),
            stdout_read.output,
            stderr_read.output,
            message,
        ));
    }
    if stopped_early {
        let output = match status {
            Some(status) => ProcessOutput::from_parts(status, Vec::new(), stderr_read.output),
            None => ProcessOutput {
                exit_code: None,
                signal: None,
                success: false,
                stdout: Vec::new(),
                stderr: stderr_read.output,
            },
        };
        return Ok(StreamedProcessOutput {
            output,
            stopped_early: true,
        });
    }
    let status = status.ok_or_else(|| {
        process_failure(
            spec,
            ProcessFailureKind::Io,
            "process ended without an exit status",
            true,
        )
    })?;
    if spec.checkout_input.is_some() && status.success() && written != input.len() {
        return Err(started_failure(
            spec,
            ProcessFailureKind::Io,
            Some(&status),
            stdout_read.output,
            stderr_read.output,
            "Git did not consume the complete checkout selection".into(),
        ));
    }
    // A command may exit without reading all its input; its exit status, not the
    // broken pipe, says whether it succeeded.
    let stdin_error = stdin_error
        .filter(|error| error.kind() != io::ErrorKind::BrokenPipe)
        .map(|error| format!("stdin: {error}"));
    if let Some(message) = stdin_error.or(pipe_error) {
        return Err(started_failure(
            spec,
            ProcessFailureKind::Io,
            Some(&status),
            stdout_read.output,
            stderr_read.output,
            message,
        ));
    }
    Ok(StreamedProcessOutput {
        output: ProcessOutput::from_parts(status, stdout_read.output, stderr_read.output),
        stopped_early: false,
    })
}

fn started_failure(
    spec: &CommandSpec,
    kind: ProcessFailureKind,
    status: Option<&ExitStatus>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    message: String,
) -> ProcessFailure {
    ProcessFailure {
        kind,
        program: spec.program.clone(),
        exit_code: status.and_then(ExitStatus::code),
        signal: status.and_then(exit_signal),
        stdout: failure_excerpt(stdout),
        stderr: failure_excerpt(stderr),
        message,
        started: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::ExitStatusExt;

    fn hold_executable_open_for_writing(path: &Path) -> Child {
        fs::write(path, b"#!/bin/sh\nprintf started\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        let mut writer = Command::new("/bin/sh")
            .args(["-c", "exec 3>>\"$1\"; echo ready; read _", "writer"])
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(writer.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready, "ready\n");
        writer
    }

    #[test]
    fn a_briefly_busy_executable_starts_once_its_writer_closes() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("run");
        let mut writer = hold_executable_open_for_writing(&path);
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            drop(writer.stdin.take());
            writer.wait().unwrap();
        });
        let result = SystemProcessExecutor.execute(
            &CommandSpec::new(&path).timeout(Duration::from_secs(5)),
            &CancellationToken::new(),
        );
        release.join().unwrap();
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.stdout, b"started");
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "Darwin has no ETXTBSY: an executable open for writing still runs"
    )]
    fn an_executable_held_open_for_writing_fails_to_start_after_bounded_retries() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("run");
        let mut writer = hold_executable_open_for_writing(&path);
        let start = Instant::now();
        let result = SystemProcessExecutor.execute(
            &CommandSpec::new(&path).timeout(Duration::from_secs(5)),
            &CancellationToken::new(),
        );
        let elapsed = start.elapsed();
        drop(writer.stdin.take());
        writer.wait().unwrap();
        let failure = result.unwrap_err();
        assert_eq!(failure.kind, ProcessFailureKind::Spawn);
        assert!(!failure.started);
        assert!(elapsed < Duration::from_secs(2));
    }

    #[test]
    fn readiness_wait_uses_the_deadline_instead_of_a_polling_interval() {
        let now = Instant::now();
        assert_eq!(timeout_milliseconds(None, now), -1);
        for milliseconds in [15, 5_000, 120_000] {
            let deadline = now + Duration::from_millis(milliseconds);
            assert_eq!(
                timeout_milliseconds(Some(deadline), now),
                milliseconds as i32
            );
        }
    }

    #[test]
    fn readiness_wait_rounds_remaining_time_up_and_expires_at_zero() {
        let now = Instant::now();
        for (nanoseconds, expected) in [
            (0, 0),
            (1, 1),
            (999_999, 1),
            (1_000_000, 1),
            (1_000_001, 2),
            (999_999_999, 1_000),
            (1_000_000_000, 1_000),
            (1_000_000_001, 1_001),
        ] {
            let deadline = now + Duration::from_nanos(nanoseconds);
            assert_eq!(timeout_milliseconds(Some(deadline), now), expected);
        }
        assert_eq!(
            timeout_milliseconds(Some(now), now + Duration::from_nanos(1)),
            0
        );
    }

    #[test]
    fn readiness_wait_saturates_without_turning_into_an_unbounded_wait() {
        let now = Instant::now();
        let maximum = Duration::from_millis(i32::MAX as u64);
        for remaining in [
            maximum,
            maximum + Duration::from_nanos(1),
            maximum + Duration::from_millis(1),
        ] {
            assert_eq!(timeout_milliseconds(Some(now + remaining), now), i32::MAX);
        }
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the fixture reaches the retained directory through /proc"
    )]
    fn polled_io_uses_the_retained_directory_after_its_path_is_replaced() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = temporary.path().join("selected");
        fs::create_dir(&selected).unwrap();
        fs::write(selected.join("payload"), b"original directory\n").unwrap();
        let root = crate::fs_safety::Root::open(&selected).unwrap();
        let retained = Arc::new(root.retained_directory().unwrap());
        let descriptor = retained.as_raw_fd();
        let input = vec![b'x'; 2 * 1024 * 1024];
        let command = CommandSpec::new("/bin/sh")
            .args([
                "-c",
                "cat \"$1\"; printf 'retained stderr\\n' >&2; cat",
                "fixture",
            ])
            .arg(format!("/proc/self/fd/{descriptor}/payload"))
            .inherit_file(retained.clone())
            .unwrap()
            .stdin(input.clone())
            .output_limits(3 * 1024 * 1024, 1024)
            .timeout(Duration::from_secs(5));
        drop(retained);
        drop(root);
        let original = temporary.path().join("original");
        fs::rename(&selected, &original).unwrap();
        fs::create_dir(&selected).unwrap();
        fs::write(selected.join("payload"), b"replacement must survive\n").unwrap();

        let output = SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .unwrap();
        assert!(output.success);
        assert_eq!(output.stderr, b"retained stderr\n");
        assert_eq!(
            output.stdout.len(),
            b"original directory\n".len() + input.len()
        );
        assert!(output.stdout.starts_with(b"original directory\n"));
        assert_eq!(&output.stdout[b"original directory\n".len()..], input);
        assert_eq!(
            fs::read(original.join("payload")).unwrap(),
            b"original directory\n"
        );
        assert_eq!(
            fs::read(selected.join("payload")).unwrap(),
            b"replacement must survive\n"
        );
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the census counts threads through /proc"
    )]
    fn git_calls_do_not_create_helper_threads() {
        const CHILD: &str = "CAGENTS_PROCESS_THREAD_CENSUS";
        if std::env::var_os(CHILD).is_none() {
            // Isolate from other parallel tests so their threads cannot skew
            // the census. This is a real Git invocation, not a source assertion.
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "process::poll::tests::git_calls_do_not_create_helper_threads",
                    "--test-threads=1",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("git_call_threads="));
            print!("{}", String::from_utf8_lossy(&output.stdout));
            return;
        }
        let baseline = fs::read_dir("/proc/self/task").unwrap().count();
        let command = CommandSpec::new("git")
            .args([
                "-c",
                "alias.census=!find /proc/\"$CENSUS_PARENT\"/task -mindepth 1 -maxdepth 1 | wc -l",
                "census",
            ])
            .env("CENSUS_PARENT", std::process::id().to_string())
            .timeout(Duration::from_secs(5));
        for _ in 0..5 {
            let output = SystemProcessExecutor
                .execute(&command, &CancellationToken::new())
                .unwrap();
            assert!(
                output.success,
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let measured: usize = String::from_utf8(output.stdout)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            println!("baseline_threads={baseline} git_call_threads={measured}");
            assert!(
                measured <= baseline,
                "Git invocation added {} helper threads",
                measured.saturating_sub(baseline)
            );
        }
    }

    #[test]
    fn full_stdout_stderr_and_large_stdin_make_progress_together() {
        let input: Vec<u8> = (0..2 * 1024 * 1024)
            .map(|index| (index % 251) as u8)
            .collect();
        let command = CommandSpec::new("/bin/sh")
            .args([
                "-c",
                "head -c 262144 /dev/zero; head -c 262144 /dev/zero >&2; cat",
            ])
            .stdin(input.clone())
            .output_limits(3 * 1024 * 1024, 512 * 1024)
            .timeout(Duration::from_secs(10));
        let output = SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .unwrap();
        assert!(output.success);
        assert_eq!(output.stderr, vec![0; 262144]);
        assert_eq!(output.stdout.len(), 262144 + input.len());
        assert!(output.stdout[..262144].iter().all(|byte| *byte == 0));
        assert_eq!(&output.stdout[262144..], input);
    }

    #[test]
    fn cancellation_wakes_poll_when_child_will_not_read_large_input() {
        let directory = tempfile::tempdir().unwrap();
        let ready = directory.path().join("ready");
        let cancellation = CancellationToken::new();
        let canceller = cancellation.clone();
        let command = CommandSpec::new("/bin/sh")
            .args(["-c", "printf ready > \"$READY\"; exec sleep 300"])
            .env("READY", ready.as_os_str())
            .stdin(vec![b'x'; 2 * 1024 * 1024])
            .timeout(Duration::from_secs(30));
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !ready.exists() {
                assert!(Instant::now() < deadline, "child never started");
                thread::sleep(Duration::from_millis(1));
            }
            canceller.cancel();
        });
        let start = Instant::now();
        let failure = SystemProcessExecutor
            .execute(&command, &cancellation)
            .unwrap_err();
        worker.join().unwrap();
        assert_eq!(failure.kind, ProcessFailureKind::Cancelled);
        assert!(failure.started);
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(lock_wakers(&cancellation.0).is_empty());
    }

    #[test]
    fn externally_reaped_leader_cannot_authorize_group_signals() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let identity = child_identity(&child).unwrap();
        child.wait().unwrap();
        let mut retained = PolledChild::new(child, identity);
        assert!(
            !retained.signal(SIGKILL),
            "reaped original process is no longer an owned group leader"
        );
        assert!(!retained.owned);
        assert!(retained.finish(true).is_some());
    }

    #[test]
    fn cancellation_descriptor_registration_is_nonblocking_and_deregistered() {
        let cancellation = CancellationToken::new();
        let wake = crate::descriptor::wake().unwrap();
        let registration = cancellation
            .register_notifier(CancellationNotifier::Descriptor(Arc::clone(&wake.notify)));
        cancellation.cancel();
        let mut watched = libc::pollfd {
            fd: wake.watch.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: this borrowed eventfd remains owned by descriptor.
        assert_eq!(unsafe { libc::poll(&mut watched, 1, 0) }, 1);
        drop(registration);
        assert!(lock_wakers(&cancellation.0).is_empty());
    }

    #[test]
    fn cancellation_and_timeout_keep_both_failure_excerpts_bounded() {
        for cancel in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let ready = directory.path().join("output-written");
            let cancellation = CancellationToken::new();
            let canceller = cancellation.clone();
            let written = ready.clone();
            let worker = cancel.then(|| {
                thread::spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !written.exists() {
                        assert!(
                            Instant::now() < deadline,
                            "both output streams never completed"
                        );
                        thread::sleep(Duration::from_millis(1));
                    }
                    canceller.cancel();
                })
            });
            let command = CommandSpec::new("/bin/sh")
                .args([
                    "-c",
                    "head -c 262144 /dev/zero; head -c 262144 /dev/zero >&2; \
                     printf ready > \"$READY\"; exec sleep 300",
                ])
                .env("READY", ready.as_os_str())
                .output_limits(512 * 1024, 512 * 1024)
                .timeout(Duration::from_secs(if cancel { 10 } else { 2 }));
            let outcome = SystemProcessExecutor.execute(&command, &cancellation);
            if let Some(worker) = worker {
                worker.join().unwrap();
            }
            let failure = outcome.unwrap_err();
            assert!(
                ready.exists(),
                "the actual child filled both capture streams"
            );
            assert_eq!(
                failure.kind,
                if cancel {
                    ProcessFailureKind::Cancelled
                } else {
                    ProcessFailureKind::TimedOut
                }
            );
            assert_eq!(failure.stdout.len(), FAILURE_EXCERPT_LIMIT);
            assert_eq!(failure.stderr.len(), FAILURE_EXCERPT_LIMIT);
            assert!(failure.stdout.iter().all(|byte| *byte == 0));
            assert!(failure.stderr.iter().all(|byte| *byte == 0));
        }
    }

    #[test]
    fn a_command_keeping_its_ends_outprints_its_limit_and_finishes() {
        let command = CommandSpec::new("/bin/sh")
            .args([
                "-c",
                "echo first >&2; yes noise | head -c 1048576 >&2; echo; echo last >&2; exit 1",
            ])
            .keep_output_ends()
            .without_timeout();
        let output = SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .unwrap();
        assert_eq!(output.exit_code, Some(1));
        assert!(output.stderr.len() <= FAILURE_EXCERPT_LIMIT);
        assert!(output.stderr.starts_with(b"first\nnoise\n"));
        assert!(output.stderr.ends_with(b"last\n"));
    }

    #[test]
    fn a_process_a_hook_left_running_does_not_hold_its_command() {
        let command = CommandSpec::new("/bin/sh")
            .args(["-c", "sleep 60 & echo done"])
            .keep_output_ends()
            .without_timeout();
        let started = Instant::now();
        let output = SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .unwrap();
        assert!(output.success);
        assert_eq!(output.stdout, b"done\n");
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn a_command_that_is_over_is_not_late_for_what_it_left_running() {
        let command = CommandSpec::new("/bin/sh")
            .args(["-c", "sleep 60 & echo done"])
            .keep_output_ends()
            .timeout(LINGERING_OUTPUT / 2);
        let output = SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .unwrap();
        assert!(output.success);
        assert_eq!(output.stdout, b"done\n");
    }

    #[test]
    fn a_process_a_hook_left_running_can_go_on_printing() {
        let directory = tempfile::tempdir().unwrap();
        let go = directory.path().join("go");
        let survived = directory.path().join("survived");
        let script = format!(
            "(tries=0; while [ ! -e '{}' ] && [ $tries -lt 1200 ]; do \
             sleep 0.05; tries=$((tries + 1)); done; \
             echo late; echo late >&2; : > '{}') & echo done",
            go.display(),
            survived.display()
        );
        let command = CommandSpec::new("/bin/sh")
            .args(["-c".to_owned(), script])
            .keep_output_ends()
            .without_timeout();
        let output = SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .unwrap();
        assert_eq!(output.stdout, b"done\n");
        assert!(!survived.exists());

        fs::write(&go, b"").unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !survived.exists() {
            assert!(Instant::now() < deadline, "its next line ended it");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_command_that_fails_without_reading_its_input_reports_its_own_failure() {
        let command = CommandSpec::new("/bin/sh")
            .args(["-c", "exec 0<&-; echo refused >&2; exit 3"])
            .stdin(vec![b'x'; 2 * 1024 * 1024])
            .timeout(Duration::from_secs(5));
        let output = SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .unwrap();
        assert_eq!(output.exit_code, Some(3));
        assert_eq!(output.stderr, b"refused\n");
    }

    #[test]
    fn a_clean_exit_that_closes_its_input_succeeds_with_its_full_output() {
        let command = CommandSpec::new("/bin/sh")
            .args([
                "-c",
                "exec 0<&-; head -c 262144 /dev/zero; head -c 262144 /dev/zero >&2",
            ])
            .stdin(vec![b'x'; 2 * 1024 * 1024])
            .output_limits(512 * 1024, 512 * 1024)
            .timeout(Duration::from_secs(5));
        let output = SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .unwrap();
        assert!(output.success);
        assert_eq!(output.exit_code, Some(0));
        assert_eq!(output.stdout.len(), 262144);
        assert_eq!(output.stderr.len(), 262144);
        assert!(output.stdout.iter().all(|byte| *byte == 0));
        assert!(output.stderr.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn started_io_failure_keeps_both_excerpts_bounded() {
        let command = CommandSpec::new("/bin/sh");
        let status = ExitStatus::from_raw(0);
        let failure = started_failure(
            &command,
            ProcessFailureKind::Io,
            Some(&status),
            vec![0; 262144],
            vec![0; 262144],
            "stdin: failed to write whole input".into(),
        );
        assert_eq!(failure.kind, ProcessFailureKind::Io);
        assert_eq!(failure.exit_code, Some(0));
        assert_eq!(failure.signal, None);
        assert!(failure.started);
        assert_eq!(failure.message, "stdin: failed to write whole input");
        assert_eq!(failure.stdout.len(), FAILURE_EXCERPT_LIMIT);
        assert_eq!(failure.stderr.len(), FAILURE_EXCERPT_LIMIT);
        assert!(failure.stdout.iter().all(|byte| *byte == 0));
        assert!(failure.stderr.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn streaming_stdout_stops_unbounded_producer_cleanly_without_buffering() {
        let command = CommandSpec::new("/bin/sh")
            .args(["-c", "exec cat /dev/zero"])
            .output_limits(64 * 1024 * 1024, DEFAULT_STDERR_LIMIT)
            .timeout(Duration::from_secs(5));
        let mut seen = 0usize;
        let streamed = SystemProcessExecutor
            .execute_streaming_stdout(&command, &CancellationToken::new(), &mut |chunk| {
                seen += chunk.len();
                if seen >= 64 * 1024 {
                    StreamControl::Stop
                } else {
                    StreamControl::Continue
                }
            })
            .unwrap();
        assert!(streamed.stopped_early);
        assert!(streamed.output.stdout.is_empty());
        assert!((64 * 1024..512 * 1024).contains(&seen), "seen={seen}");
    }
}
