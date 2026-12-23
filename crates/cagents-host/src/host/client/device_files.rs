//! Tells a window on another computer when files here change, and searches
//! them for it.

use super::*;
use crate::{
    device_service, file_search,
    file_watch::{self, HOLD, Observed, Target, Watched, paths::PathWatch},
    process::CancellationToken,
};
use std::{path::Path, sync::mpsc};

/// Changes that come together, such as a file's new contents and its new
/// name, are told together.
const TOGETHER: Duration = Duration::from_millis(60);

/// How often a checkout that keeps changing is told of. Each telling has the
/// window read its status again.
const CHECKOUT_PACE: Duration = Duration::from_secs(1);

fn refused(message: String) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
}

/// Admitted as listing the folder is: a window that may read a file may ask
/// whether it changed or what it holds.
fn admit(host: &SharedHost, client_id: ClientId, path: &Path) -> Result<(), ProtocolError> {
    let gate = control_gate(host);
    let _shared = gate.shared();
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::DeviceOperation {
            operation: device_service::Operation::ListPage {
                path: path.to_owned(),
                after: None,
            },
        },
    )
}

pub(super) fn search(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    request: &str,
) -> Result<String, ProtocolError> {
    let request = file_search::Request::decode(request).map_err(refused)?;
    admit(host, client_id, request.root())?;
    abandonment::while_connected(stream, |cancel| file_search::carry_out(&request, cancel))
        .and_then(|reply| reply.encode())
        .map_err(refused)
}

pub(super) fn watch(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    request: &str,
) -> Result<String, ProtocolError> {
    let request = file_watch::Request::decode(request).map_err(refused)?;
    for Watched { target, .. } in &request.targets {
        admit(host, client_id, target.path())?;
    }
    let observed = abandonment::while_connected(stream, |cancel| {
        wait(host, &request.targets, cancel, Instant::now() + HOLD)
    });
    file_watch::Reply { observed }.encode().map_err(refused)
}

/// What is known of `targets` once it is not what the window has seen, or at
/// `until`.
fn wait(
    host: &SharedHost,
    targets: &[Watched],
    cancel: &CancellationToken,
    until: Instant,
) -> Vec<Observed> {
    let asked = Instant::now();
    let (wake, woken) = mpsc::sync_channel(1);
    let _cancelled = cancel.register_signal(wake.clone());
    // Watched before they are looked at, so that nothing falls in between.
    let paths = PathWatch::new({
        let wake = wake.clone();
        move || {
            let _ = wake.try_send(());
        }
    });
    let named: Vec<_> = targets
        .iter()
        .map(|watched| &watched.target)
        .filter(|target| !matches!(target, Target::Checkout(_)))
        .cloned()
        .collect();
    if !named.is_empty() {
        paths.arm(named);
    }
    let watches = host.services().checkout_watches();
    let checkouts: Vec<_> = targets
        .iter()
        .map(|watched| match &watched.target {
            Target::Checkout(root) => Some(watches.watch(root, wake.clone(), cancel)),
            Target::File(_) | Target::Folder(_) => None,
        })
        .collect();
    loop {
        let unwatched = paths.error();
        // `None` for a checkout whose folders are still being found.
        let observed: Option<Vec<_>> = targets
            .iter()
            .zip(&checkouts)
            .map(|(watched, checkout)| match (checkout, &unwatched) {
                (Some(Ok(checkout)), _) => checkout.observed(),
                (Some(Err(error)), _) | (None, Some(error)) => {
                    Some(Observed::Unwatched(error.clone()))
                }
                (None, None) => Some(file_watch::stamp(watched.target.path())),
            })
            .collect();
        let now = Instant::now();
        let until = match observed {
            Some(observed) => {
                let moved = |(watched, observed): (&Watched, &Observed)| {
                    watched.seen.as_ref() != Some(observed)
                };
                let news = targets.iter().zip(&observed).any(moved);
                // Nothing but a checkout the window already shows.
                let paced = news
                    && !targets
                        .iter()
                        .zip(&observed)
                        .filter(|pair| moved(*pair))
                        .any(|(watched, _)| {
                            watched.seen.is_none() || !matches!(watched.target, Target::Checkout(_))
                        });
                let answer_at = match (news, paced) {
                    (false, _) => until,
                    (true, false) => now,
                    (true, true) => until.min(asked + CHECKOUT_PACE),
                };
                if now >= answer_at || cancel.is_cancelled() {
                    return observed;
                }
                answer_at
            }
            None if now >= until || cancel.is_cancelled() => {
                return targets
                    .iter()
                    .map(|_| Observed::Unwatched("It took too long to watch.".into()))
                    .collect();
            }
            None => until,
        };
        if woken
            .recv_timeout(until.saturating_duration_since(now))
            .is_ok()
            && !cancel.is_cancelled()
        {
            std::thread::sleep(TOGETHER);
        }
    }
}
