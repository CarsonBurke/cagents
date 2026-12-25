//! `cagents network`: answers another computer about the cagents installed
//! here; see [`crate::install::network`].

use super::find_runtime_directory;
use crate::{
    install::{
        Install,
        network::{self, Here, Service},
    },
    terminal::ipc::{
        any_version::{self, AskError},
        local_daemon_socket_path,
    },
};
use std::{
    io,
    time::{Duration, Instant},
};

/// A service that is there says who it is at once, unless it is just being
/// replaced.
const PATIENCE: Duration = Duration::from_secs(2);

/// Answers on standard output what standard input asks, until that ends.
pub fn serve_network() -> io::Result<()> {
    // Without one, as before anybody has logged in, there is no service, and
    // the rest can still be answered.
    let _ = find_runtime_directory();
    let here = Here {
        version: crate::version(),
        install: Install::of_running().map(|(install, _)| install),
        service: &service,
        agent: std::env::var_os(crate::agent_execution::AUTHORITY_ENV).is_some(),
    };
    network::serve(io::stdin(), io::stdout().lock(), &here)
}

fn service() -> Option<Service> {
    let socket = local_daemon_socket_path().ok()?;
    match any_version::hello(&socket, Instant::now() + PATIENCE) {
        Ok(hello) => Some(Service {
            version: hello.version,
            serving: hello.serving,
            tree: hello.tree,
        }),
        Err(AskError::Unreachable(_)) => None,
        // It is from before this contract, or has no time to answer.
        Err(_) => Some(Service {
            version: "unknown".into(),
            ..Service::default()
        }),
    }
}
