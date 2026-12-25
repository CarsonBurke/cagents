//! Whether a service comes up on the copies.
//!
//! Opening every database tells most of what can go wrong with a version, but
//! not whether it starts: `cagentsd --start-in DIR` does all that a start does
//! with `DIR/data` for its data and `DIR/run` for its runtime directory. What
//! acts outside of DIR isn't even built there, since the copies name helpers,
//! schedules, mail and computers that are real.

use std::{
    io::{self, BufRead as _},
    os::unix::process::ExitStatusExt,
    path::Path,
    process::{Child, ChildStderr, Command, ExitStatus, Stdio},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use super::{RESERVE, Refusal, free_space, no_place, passes, unquoted};
use crate::{
    control::{ControlClient, ControlError, is_timeout_error},
    daemon::{NEWER_STORE_EXIT, supervision::SUPERVISOR_ENV},
    secure_file,
    terminal_ipc::any_version::{AskError, hello},
};

/// The runtime directory of a start, and its socket there.
const RUNTIME: &str = "run";
const SOCKET: &str = "cagentsd.sock";

/// A start takes about a second. One that takes this long says more about what
/// else this computer does than about the version.
const PATIENCE: Duration = Duration::from_secs(45);
/// For one answer within that.
const ANSWER: Duration = Duration::from_secs(5);
const PAUSE: Duration = Duration::from_millis(25);
/// For repeating what a service that ended said last.
const LAST_WORDS: Duration = Duration::from_secs(1);

/// How to start a service, and what to ask it once it serves.
pub(super) struct Start<'a> {
    pub(super) command: &'a dyn Fn(&Path) -> io::Result<Command>,
    pub(super) window: fn(&Path) -> Result<(), ControlError>,
    pub(super) patience: Duration,
}

impl Start<'static> {
    /// A start of this version.
    pub(super) const OWN: Self = Self {
        command: &|directory| {
            let mut command = Command::new(std::env::current_exe()?);
            command
                .arg("--start-in")
                .arg(directory)
                // Nor would anybody start it again once it is killed here.
                .env(SUPERVISOR_ENV, "off");
            Ok(command)
        },
        window: first_window,
        patience: PATIENCE,
    };
}

impl Start<'_> {
    /// Starts a service on the copies in `directory`, which is absolute, and
    /// once more on what the first one left there, as after a reboot. Each is
    /// killed as soon as it has served a window: a service must be able to end
    /// like that at any time.
    pub(super) fn twice(&self, directory: &Path) -> Result<(), Refusal> {
        let runtime = directory.join(RUNTIME);
        let socket = runtime.join(SOCKET);
        if !crate::descriptor::socket_fits(&socket) {
            // A service elsewhere has a shorter path, so this is no reason
            // against the version. The databases themselves have been tried.
            eprintln!("cagentsd: the copies lie too deep for a start on them");
            return Ok(());
        }
        for _ in 0..2 {
            match std::fs::remove_dir_all(&runtime) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    return Err(no_place(error));
                }
                _ => secure_file::prepare_private_directory(&runtime).map_err(no_place)?,
            }
            self.once(directory, &socket)?;
        }
        Ok(())
    }

    fn once(&self, directory: &Path, socket: &Path) -> Result<(), Refusal> {
        let version = crate::version();
        let mut service = (self.command)(directory)
            .and_then(|mut command| {
                command
                    // Ends with this process, as this one does with whoever
                    // asked: it reads nothing but the end of this.
                    .stdin(Stdio::piped())
                    // Whoever asked reads an answer from this one's.
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .spawn()
            })
            .map(|mut process| {
                let errors = process.stderr.take().and_then(pass_on);
                Service { process, errors }
            })
            .map_err(|error| {
                Refusal::passing(format!(
                    "cagents {version} can't be started on the copies now: {error}"
                ))
            })?;
        let until = Instant::now() + self.patience;
        loop {
            if let Ok(Some(status)) = service.process.try_wait() {
                return Err(ended(status, directory));
            }
            let now = Instant::now();
            if now >= until {
                return Err(Refusal::passing(format!(
                    "cagents {version} takes too long to start on what is saved here."
                )));
            }
            match hello(socket, until.min(now + ANSWER)) {
                Ok(hello) if hello.serving => break,
                Err(AskError::Refused(_) | AskError::Unreadable(_)) => {
                    return Err(Refusal::lasting(format!(
                        "cagents {version} starts on what is saved here, but doesn't say that it \
                         serves."
                    )));
                }
                // It isn't there yet, or not ready.
                _ => thread::sleep(PAUSE),
            }
        }
        (self.window)(socket).map_err(|error| {
            // A service that ended under the question tells more than the
            // connection that it took along.
            match service.process.try_wait() {
                Ok(Some(status)) => ended(status, directory),
                _ => {
                    let slow = takes_time(&error);
                    let error = unquoted(&error.to_string());
                    Refusal {
                        passing: slow || passes(&error),
                        reason: format!(
                            "cagents {version} starts on what is saved here, but opens no window \
                             on it: {error}"
                        ),
                    }
                }
            }
        })
    }
}

/// A service on the copies, for as long as this is kept.
struct Service {
    process: Child,
    /// Repeats what it says until it has ended.
    errors: Option<JoinHandle<()>>,
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        // Why it ended by itself is the last that it said, and this process may
        // end right after it.
        let until = Instant::now() + LAST_WORDS;
        while self.errors.as_ref().is_some_and(|it| !it.is_finished()) && Instant::now() < until {
            thread::sleep(PAUSE);
        }
    }
}

/// Repeats what a service says on its way, for whoever keeps this process's
/// errors, without what it quotes from the copies.
fn pass_on(errors: ChildStderr) -> Option<JoinHandle<()>> {
    // Read to its end, or the service would stop at a full pipe.
    thread::Builder::new()
        .name("cagents-try-errors".into())
        .spawn(move || {
            for line in io::BufReader::new(errors)
                .split(b'\n')
                .map_while(Result::ok)
            {
                eprintln!("{}", unquoted(&String::from_utf8_lossy(&line)));
            }
        })
        .inspect_err(|error| {
            tracing::warn!(%error, "what a service on the copies says is lost");
        })
        .ok()
}

/// The service on the copies in `directory` ended with `status` by itself.
fn ended(status: ExitStatus, directory: &Path) -> Refusal {
    let version = crate::version();
    Refusal {
        reason: if status.code() == Some(NEWER_STORE_EXIT.into()) {
            format!("cagents {version} can't use what is saved here.")
        } else {
            format!("cagents {version} ends when it starts on what is saved here ({status}).")
        },
        // Killed: this computer had no memory left. Else the disk may be full.
        passing: status.signal() == Some(libc::SIGKILL)
            || free_space(directory).is_ok_and(|free| free < RESERVE),
    }
}

/// Connects as a window does and reads what it shows first.
fn first_window(socket: &Path) -> Result<(), ControlError> {
    let mut window = ControlClient::connect(socket)?;
    window.read_workspace_model()?;
    window.list()?;
    Ok(())
}

/// Whether a window that got `error` would only have to ask again. Whoever
/// tries a version leaves everything else on this computer ahead of it.
fn takes_time(error: &ControlError) -> bool {
    match error {
        ControlError::NotSent(error) => takes_time(error),
        ControlError::Connect(error) => error.kind() == io::ErrorKind::TimedOut,
        ControlError::Remote { retryable, .. }
        | ControlError::ConnectionRejected { retryable, .. } => *retryable,
        error => is_timeout_error(error),
    }
}

#[cfg(test)]
mod tests;
