//! Tells a window which repositories the projects here come from, once that is
//! other than it knows.

use super::*;
use crate::{
    file_watch::paths::PathWatch,
    host::{
        agent_execution::terminals::{Guardrail, admit_person_only},
        project_origins::{Registered, watched},
        workspace,
    },
    process::CancellationToken,
    project_origins::{MAX_PROJECTS, Reply, Request},
};
use std::sync::{PoisonError, mpsc};

/// How often something that keeps changing, such as a repository's settings
/// while a program writes them, is looked at.
const PACE: Duration = Duration::from_secs(1);

fn refused(message: String) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
}

pub(super) fn answer(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    request: &str,
) -> Result<String, ProtocolError> {
    {
        // Held only to admit it, as the request may wait for minutes.
        let gate = control_gate(host);
        let _shared = gate.shared();
        admit_shared_request(host, client_id, &ClientRequest::ReadWorkspaceModel)?;
        admit_person_only(host, client_id, Guardrail::Origins)?;
    }
    let request = Request::decode(request).map_err(refused)?;
    abandonment::while_connected(stream, |cancel| wait(host, &request, cancel))?
        .encode()
        .map_err(refused)
}

/// The projects this computer's registry has, open and closed.
fn projects(host: &SharedHost) -> Result<Vec<Registered>, ProtocolError> {
    let registry = workspace::writer(host)?;
    let known = registry
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .known_projects()
        .map_err(|error| ProtocolError::new(ProtocolErrorCode::Internal, error, true))?;
    if known.len() > MAX_PROJECTS {
        return Err(refused(format!(
            "This computer has more than {MAX_PROJECTS} projects."
        )));
    }
    Ok(known
        .into_iter()
        .map(|(path, closed)| Registered { path, closed })
        .collect())
}

/// What is known of the projects once it is other than `request` has seen, or
/// when it has been held long enough.
fn wait(
    host: &SharedHost,
    request: &Request,
    cancel: &CancellationToken,
) -> Result<Reply, ProtocolError> {
    let until = Instant::now() + request.hold();
    let origins = host.services().project_origins();
    let (wake, woken) = mpsc::sync_channel(1);
    let _cancelled = cancel.register_signal(wake.clone());
    let _waiting = origins.wait(wake.clone());
    let paths = PathWatch::new(move || {
        let _ = wake.try_send(());
    });
    let mut armed = Vec::new();
    let mut fresh = request.seen.is_none();
    loop {
        let projects = projects(host)?;
        // Watched before they are read, so that nothing falls in between.
        let targets = watched(&projects);
        if targets != armed {
            paths.arm(targets.clone());
            armed = targets;
        }
        let told = Reply::new(origins.read(&projects, &request.histories, fresh, cancel))
            .map_err(refused)?;
        fresh = false;
        let now = Instant::now();
        if request.seen.as_ref() != Some(&told.token) || now >= until || cancel.is_cancelled() {
            return Ok(told);
        }
        if woken
            .recv_timeout(until.saturating_duration_since(now))
            .is_ok()
            && !cancel.is_cancelled()
        {
            std::thread::sleep(PACE);
        }
    }
}
