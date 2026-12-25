//! Searches asked of the selected device.

use super::{
    text::{Buffers, Match, Options, Outcome, remote},
    *,
};
use crate::{device_service::Unanswered, terminal_ipc::named};
use std::time::Duration;

/// Follows "NAME runs an older cagents that".
const CANNOT_SEARCH: &str = "can't search its files";
const CANNOT_SEARCH_TEXT: &str = "can't search the text of its files";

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

/// What [`text::search`] finds beneath the selected device's `root`, with
/// `buffers` searched in place of what the device has. Nothing of a search
/// that `cancel` stopped is kept.
pub fn text_on_device(
    root: &Path,
    query: &str,
    options: &Options,
    buffers: &Buffers,
    cancel: &CancellationToken,
) -> Result<(Vec<Match>, Outcome), Unanswered> {
    let asked = remote::Request::new(root, query, options, buffers).map_err(Unanswered::Refused)?;
    let request = asked.encode().map_err(Unanswered::Refused)?;
    let answered = crate::device_service::request_named(
        named::SearchText(request),
        WITHIN,
        cancel,
        CANNOT_SEARCH_TEXT,
    );
    // Stopping closes the connection, which is no failure to tell of.
    if cancel.is_cancelled() {
        return Ok((Vec::new(), Outcome::Cancelled));
    }
    remote::Reply::decode(&answered?)
        .and_then(|reply| reply.merge(&asked, buffers, cancel))
        .map_err(Unanswered::Refused)
}
