//! A start on copies of what is saved here, which tells whether a version can
//! serve them before anything depends on it.
//!
//! `cagentsd --start-in DIR` takes `DIR/data` for its data directory and
//! `DIR/run` for its runtime directory. It opens what a start can't do
//! without, answers windows from it, and ends with its standard input.
//!
//! The copies name helpers, schedules, messages, accounts and computers that
//! are real, so whatever acts on those isn't built here at all. Only
//! [`super::run`] takes sessions up and starts services, and nothing here
//! calls it or shares it: what a start gains there stays out of this one until
//! someone adds it. Add only what keeps to DIR.

use std::{
    io,
    path::Path,
    sync::{Arc, atomic::AtomicU64},
};

use super::{
    ClientCapacity, HostError, MAX_ACTIVE_CLIENTS, UnopenedWorkspace, model, open_chat_deliveries,
    open_workspace, reserve_serving_listener,
    state::{HostLock, HostState, SharedHost},
    taking_up,
};
use crate::{
    daemon::{self, HostLease, RuntimePaths},
    instance::{self, state_claim},
    model::DaemonRun,
};

/// Serves the copies in `directory` until whoever asked for it is gone.
pub fn start_in(directory: &Path) -> Result<(), HostError> {
    end_with_whoever_asked()?;
    keep_to(directory)?;
    crate::descriptor_limit::raise();
    let paths = RuntimePaths::discover()?;
    let proof = daemon::new_host_session_proof()?;
    // As for any start, so that two never write to the same copies.
    let lease = HostLease::acquire_with_handoff(&paths, &proof, None)?;
    let _claim = state_claim::claim_daemon_state(&paths.lock, proof.host_session_id.as_str())
        .map_err(|error| match state_claim::state_in_use(&error) {
            Some(refusal) => HostError::StateInUse(refusal.clone()),
            None => error.into(),
        })?;
    let newer = model::Registry::newer_schema().map_err(|error| {
        io::Error::other(format!("cannot read the projects and agents: {error}"))
    })?;
    if let Some(schema) = newer {
        return Err(HostError::NewerStore(schema));
    }
    let host: SharedHost = Arc::new(HostLock::new(HostState::new(DaemonRun {
        proof,
        turn: lease.turn(),
    })));
    // One that can't be opened is no reason against a start: any goes on
    // without it.
    let (deliveries, _) = open_chat_deliveries(false)?;
    host.services().set_chat_deliveries(deliveries);
    // Without its projects and agents cagents would look emptied, so an update
    // doesn't go on without them. Nor is a damaged copy repaired here.
    let (workspace, _) = open_workspace(false, true, UnopenedWorkspace::Left)?;
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .install_workspace(workspace);
    let listener = reserve_serving_listener(&paths)?;
    taking_up::receive(
        &listener,
        &host,
        &AtomicU64::new(1),
        &ClientCapacity::new(MAX_ACTIVE_CLIENTS),
        &mut Vec::new(),
        #[cfg(all(test, target_os = "linux"))]
        None,
        || false,
    )?;
    Ok(())
}

/// Has everything in this process that asks for a directory of this
/// installation find it in `directory`.
fn keep_to(directory: &Path) -> io::Result<()> {
    let refused = |reason: &str| Err(io::Error::new(io::ErrorKind::InvalidInput, reason));
    if !directory.is_absolute() {
        return refused("the directory of the copies has to be absolute");
    }
    let copies = directory.join(instance::COPIED_DATA).canonicalize()?;
    let saved = instance::project_dirs().and_then(|dirs| dirs.data_dir().canonicalize().ok());
    if saved == Some(copies) {
        return refused("these aren't copies but what is saved here");
    }
    instance::keep_to(directory)
}

/// Ends this process with its standard input, which carries nothing and which
/// whoever asked keeps open while they wait. They delete the copies then.
fn end_with_whoever_asked() -> io::Result<()> {
    std::thread::Builder::new()
        .name("cagents-copies-asker".into())
        .spawn(|| {
            let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
            std::process::exit(0);
        })
        .map(drop)
}
