//! Searches asked of the selected device.

use super::{Reply, Request, names::Names};
use crate::{device_service::Unanswered, process::CancellationToken, terminal_ipc::named};
use std::{path::Path, time::Duration};

/// Follows "NAME runs an older cagents that".
const CANNOT_SEARCH: &str = "can't search its files";

/// How long a search of a large folder on a slow device may take.
const WITHIN: Duration = Duration::from_secs(3 * 60);

fn ask(request: &Request, cancel: &CancellationToken) -> Result<Reply, Unanswered> {
    let request = request.encode().map_err(Unanswered::Refused)?;
    let reply = crate::device_service::request_named(
        named::SearchFiles(request),
        WITHIN,
        cancel,
        CANNOT_SEARCH,
    )?;
    Reply::decode(&reply).map_err(Unanswered::Refused)
}

/// Files beneath the selected device's `root` whose paths contain `query`.
pub fn names_on_device(
    root: &Path,
    query: &str,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Names, Unanswered> {
    let request = Request::Names {
        root: root.to_owned(),
        query: query.to_owned(),
        limit,
    };
    let Reply::Names(found) = ask(&request, cancel)?;
    Ok(found)
}
