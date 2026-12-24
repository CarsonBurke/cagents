//! Searches for the computer this window works with: carried out here, or
//! asked of the selected device.

use super::*;
use crate::{device_service::Unanswered, terminal_ipc::named};
use std::time::Duration;

/// Follows "NAME runs an older cagents that".
const CANNOT_SEARCH: &str = "can't search what its files hold";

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

fn unexpected() -> Unanswered {
    Unanswered::Refused("The device gave an unexpected answer.".into())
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
    match ask(&request, cancel)? {
        Reply::Names(found) => Ok(found),
        Reply::Contents(_) => Err(unexpected()),
    }
}

/// Lines beneath `root` that match `query`, on the computer this window works
/// with.
pub fn search_contents(
    root: &Path,
    query: &str,
    options: Options,
    cancel: &CancellationToken,
) -> Result<Contents, String> {
    if !crate::device::is_remote() {
        return contents::collect(root, query, options, cancel);
    }
    let request = Request::Contents {
        root: root.to_owned(),
        query: query.to_owned(),
        options,
    };
    match ask(&request, cancel)? {
        Reply::Contents(found) => Ok(found),
        Reply::Names(_) => Err(unexpected().into()),
    }
}
