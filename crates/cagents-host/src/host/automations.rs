//! Daemon-owned automation coordination. Process execution and clock planning
//! stay outside HostState and SQLite transactions.

mod agent_changes;
mod builtins;
mod changes;
pub(super) mod merges;
pub(super) mod new_candidates;
mod notification_event;
mod notifications;
pub(super) mod precheck;
pub(super) mod prompts;
mod sign_in_notices;
pub(super) use crate::automations::schedule;
pub(super) mod service;
pub(super) mod steward;
pub(super) mod target;

pub(super) fn helper_entry() -> Option<Result<(), String>> {
    precheck::worker::entry()
}

pub(super) fn start(host: &super::state::SharedHost) -> Result<Broker, String> {
    let directories =
        crate::instance::project_dirs().ok_or("The application data directory is unavailable")?;
    let root = directories.data_dir().join("automation-prechecks");
    crate::secure_file::prepare_private_directory(&root).map_err(|e| e.to_string())?;
    let broker = Broker::start(host, root)?;
    host.services().set_automations(Some(broker.handle()));
    Ok(broker)
}

/// Has the automations looked at again, as after a run started, ended or
/// changed.
pub(super) fn wake(host: &super::state::SharedHost) {
    if let Some(handle) = host.services().automations() {
        handle.wake();
    }
    prompts::runs_changed(host);
    merges::automations_changed(host);
}

/// As [`wake`], after an automation was added, edited, removed or switched on
/// or off, which may change what linked devices are to be told.
pub(super) fn changed(host: &super::state::SharedHost) {
    prompts::automations_changed(host);
    wake(host);
}
mod broker;
pub(super) use broker::{Broker, Handle};
