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
        network::{self, Here, Preparing, Refused, Running, Service},
    },
    terminal::ipc::{
        any_version::{self, Answer, Ask, AskError},
        local_daemon_socket_path,
    },
};
use std::{
    io,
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
        service: &Daemon,
        agent: std::env::var_os(crate::agent_execution::AUTHORITY_ENV).is_some(),
    };
    network::serve(io::stdin(), io::stdout().lock(), &here)
}

/// The background service, whatever its version.
struct Daemon;

fn ask(ask: &Ask) -> Result<Answer, AskError> {
    let socket = local_daemon_socket_path().map_err(AskError::Unreachable)?;
    any_version::ask(&socket, ask, Instant::now() + PATIENCE)
}

impl Service for Daemon {
    fn running(&self) -> Option<Running> {
        let hello = match ask(&Ask::new(any_version::HELLO)) {
            Ok(answer) => answer.hello,
            Err(AskError::Unreachable(_)) => return None,
            // It is from before this contract, or has no time to answer.
            Err(_) => None,
        };
        let Some(hello) = hello else {
            return Some(Running {
                version: "unknown".into(),
                ..Running::default()
            });
        };
        let status = ask(&Ask::new(any_version::STATUS)).ok();
        let preparing = status.and_then(|answer| answer.status?.preparing);
        Some(Running {
            version: hello.version,
            serving: hello.serving,
            tree: hello.tree,
            preparing: preparing.map(|it| Preparing {
                state: it.state,
                version: it.version,
                received: it.received,
                size: it.size,
                why: it.why,
            }),
        })
    }

    fn prepare(&self, version: &str) -> Result<(), Refused> {
        let later = |why: String| Refused {
            why,
            retry: true,
            reason: None,
        };
        let answer = ask(&Ask {
            version: Some(version.to_owned()),
            ..Ask::new(any_version::PREPARE)
        });
        match answer {
            Ok(Answer {
                prepare: Some(prepare),
                ..
            }) if prepare.accepted => Ok(()),
            Ok(Answer {
                refused: Some(refused),
                ..
            }) => Err(Refused {
                reason: match refused.reason.as_deref() {
                    Some(any_version::Refused::INSTALLER) => Some(Refused::CANT.into()),
                    Some(any_version::Refused::CALLER) => Some(Refused::CALLER.into()),
                    _ => None,
                },
                why: refused.why,
                retry: refused.retry,
            }),
            Ok(_) => Err(later("The background service there is an older one".into())),
            Err(AskError::Unreachable(_)) => {
                Err(later("The background service isn't running there".into()))
            }
            Err(error) => Err(later(error.to_string())),
        }
    }
}
