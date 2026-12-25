//! `cagents network`: answers another computer about the cagents installed
//! here, and asks a device about its own; see [`crate::install::network`].

#[cfg(feature = "host")]
mod call;

#[cfg(feature = "host")]
pub use call::{Call, Ended, Heard};

use super::find_runtime_directory;
use crate::{
    install::{
        Install,
        network::{self, Here, Preparing, Refused, Running, Service, Status},
    },
    terminal::ipc::{
        any_version::{self, Answer, Ask, AskError},
        local_daemon_socket_path,
    },
};
use std::{
    io,
    path::PathBuf,
    time::{Duration, Instant},
};

/// A service that is there answers at once, unless it is just being replaced.
const PATIENCE: Duration = Duration::from_secs(2);

/// Answers on standard output what standard input asks, until that ends.
pub fn serve_network() -> io::Result<()> {
    // Without one, as before anybody has logged in, there is no service, and
    // the rest can still be answered.
    let _ = find_runtime_directory();
    let here = Here {
        version: crate::version(),
        install: Install::of_running().map(|(install, _)| install),
        service: &Daemon {
            socket: local_daemon_socket_path().ok(),
        },
        agent: std::env::var_os(crate::agent_execution::AUTHORITY_ENV).is_some(),
    };
    network::serve(io::stdin(), io::stdout().lock(), &here)
}

/// The background service, whatever its version.
struct Daemon {
    /// Where it would listen, if there can be one.
    socket: Option<PathBuf>,
}

impl Daemon {
    /// None if nobody is there.
    fn ask(&self, word: &str) -> Option<Result<Answer, AskError>> {
        let socket = self.socket.as_deref()?;
        let (ask, deadline) = (Ask::new(word), Instant::now() + PATIENCE);
        let answer = match any_version::ask(socket, &ask, deadline) {
            // One that lets another version take over ends its conversations,
            // and the other one answers at the same place.
            Err(AskError::Closed | AskError::Busy) => any_version::ask(socket, &ask, deadline),
            answer => answer,
        };
        match answer {
            // Anything else, as too many who wait, is somebody.
            Err(AskError::Unreachable(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                None
            }
            answer => Some(answer),
        }
    }
}

impl Service for Daemon {
    fn running(&self) -> Option<Running> {
        let hello = self.ask(any_version::HELLO)?;
        let Some(hello) = hello.ok().and_then(|answer| answer.hello) else {
            return Some(Running {
                version: Status::UNKNOWN.into(),
                ..Running::default()
            });
        };
        let status = self.ask(any_version::STATUS).and_then(Result::ok);
        let status = status.and_then(|answer| answer.status).unwrap_or_default();
        Some(Running {
            version: hello.version,
            serving: hello.serving,
            tree: hello.tree,
            preparing: status.preparing.map(|it| Preparing {
                state: it.state,
                version: it.version,
                received: it.received,
                size: it.size,
                why: it.why,
            }),
            trouble: status.trouble,
        })
    }

    fn look(&self) -> Result<(), Refused> {
        let later = |why: String| Refused {
            why,
            retry: true,
            reason: None,
        };
        match self.ask(any_version::PREPARE) {
            None => Err(later("The background service isn't running there".into())),
            Some(Ok(Answer {
                prepare: Some(prepare),
                ..
            })) if prepare.accepted => Ok(()),
            Some(Ok(Answer {
                refused: Some(refused),
                ..
            })) => Err(Refused {
                reason: match refused.reason.as_deref() {
                    Some(any_version::Refused::INSTALLER) => Some(Refused::CANT.into()),
                    Some(any_version::Refused::CALLER) => Some(Refused::CALLER.into()),
                    _ => None,
                },
                why: refused.why,
                retry: refused.retry,
            }),
            Some(Ok(_)) => Err(later("The background service there is an older one".into())),
            Some(Err(error)) => Err(later(error.to_string())),
        }
    }
}

#[cfg(test)]
mod tests;
