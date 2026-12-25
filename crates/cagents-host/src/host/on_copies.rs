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
//!
//! What the services keep is opened all the same, since a version that can't
//! read it would lose it. A start goes on without a store it can't open, or
//! repairs one that is damaged. This one does neither, and says which it was.

use std::{
    io,
    path::Path,
    sync::{Arc, atomic::AtomicU64},
};

use super::{
    ClientCapacity, HostError, MAX_ACTIVE_CLIENTS, model, notifications, open_workspace,
    reserve_serving_listener, schedules,
    state::{HostLock, HostState, SharedHost},
    taking_up, unfinished, work,
};
use crate::{
    chat::runtime::Deliveries,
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
    if let Some(schema) = model::Registry::newer_schema().map_err(io::Error::other)? {
        return Err(HostError::NewerStore(schema));
    }
    let host: SharedHost = Arc::new(HostLock::new(HostState::new(DaemonRun {
        proof,
        turn: lease.turn(),
    })));
    let data = instance::project_dirs()
        .ok_or_else(|| io::Error::other("the data directory is unavailable"))?
        .data_dir()
        .to_owned();
    open_stores(&data)?;
    let deliveries = Deliveries::open(&data.join(Deliveries::FILE_NAME), |path, open| open(path))
        .map_err(|error| unopened(Deliveries::FILE_NAME, &error))?;
    host.services()
        .set_chat_deliveries(Some(Arc::new(deliveries)));
    let (workspace, _) = open_workspace(false, true)?;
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

/// Opens what the services keep in `data`, as each does when it starts, and
/// closes it again: with a service would come what it does.
fn open_stores(data: &Path) -> io::Result<()> {
    type TryOut = fn(&Path) -> Result<(), String>;
    let stores: [(&str, TryOut); 4] = [
        (schedules::FILE_NAME, schedules::try_out),
        (work::FILE_NAME, work::try_out),
        (notifications::FILE_NAME, notifications::try_out),
        (unfinished::FILE_NAME, unfinished::try_out),
    ];
    for (name, try_out) in stores {
        let store = data.join(name);
        if store.try_exists()? {
            try_out(&store).map_err(|error| unopened(name, &error))?;
        }
    }
    Ok(())
}

fn unopened(name: &str, error: &str) -> io::Error {
    io::Error::other(format!("{name} can't be opened: {error}"))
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
