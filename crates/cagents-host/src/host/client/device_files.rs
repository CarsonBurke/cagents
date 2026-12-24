//! Tells a window on another computer when files here change, and searches
//! them for it.

use super::*;
use crate::{
    device_service, file_search,
    file_watch::{self, Observed, Target, Watched, paths::PathWatch},
    process::CancellationToken,
};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
};

/// Changes that come together, such as a file's new contents and its new
/// name, are told together.
const TOGETHER: Duration = Duration::from_millis(60);

/// How often something that keeps changing, such as a log or a checkout an
/// agent works in, is told of. Each telling has the window read it again.
const PACE: Duration = Duration::from_secs(1);

/// How often a checkout is told of while only files Git doesn't track change,
/// such as an ignored log beside tracked ones. Reading a checkout again takes
/// Git a while and mostly finds nothing new then.
const UNTRACKED_PACE: Duration = Duration::from_secs(5);

/// Searches under way at once. Each walks a folder, and a window that types
/// on ends the one before.
const MAX_SEARCHES: usize = 8;
static SEARCHES: AtomicUsize = AtomicUsize::new(0);

/// One of the [`MAX_SEARCHES`], until it is dropped.
struct SearchSlot;

impl SearchSlot {
    fn take() -> Option<Self> {
        SEARCHES
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |running| {
                (running < MAX_SEARCHES).then_some(running + 1)
            })
            .ok()
            .map(|_| Self)
    }
}

impl Drop for SearchSlot {
    fn drop(&mut self) {
        SEARCHES.fetch_sub(1, Ordering::Relaxed);
    }
}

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
    let _slot = SearchSlot::take().ok_or_else(|| {
        refused("This computer is already searching as much as it can. Try again shortly.".into())
    })?;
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
        wait(
            host,
            &request.targets,
            cancel,
            Instant::now() + request.hold(),
        )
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
            Target::Checkout(root) => Some(watches.watch(root, wake.clone())),
            Target::File(_) | Target::Folder(_) => None,
        })
        .collect();
    loop {
        let observed: Vec<_> = targets
            .iter()
            .zip(&checkouts)
            .map(|(watched, checkout)| match checkout {
                Some(Ok(checkout)) => checkout.observed(),
                Some(Err(error)) => Observed::Unwatched(error.clone()),
                None => paths.error_of(&watched.target).map_or_else(
                    || file_watch::stamp(watched.target.path()),
                    Observed::Unwatched,
                ),
            })
            .collect();
        let now = Instant::now();
        let answer_at = answer_at(targets, &observed, asked, until);
        if now >= answer_at || cancel.is_cancelled() {
            return observed;
        }
        if woken
            .recv_timeout(answer_at.saturating_duration_since(now))
            .is_ok()
            && !cancel.is_cancelled()
        {
            std::thread::sleep(TOGETHER);
        }
    }
}

/// When to answer a request made at `asked` with `observed`, unless more
/// happens. At once for a target the window knows nothing of, no more often
/// than every [`PACE`] or [`UNTRACKED_PACE`] for one that changed, and
/// `until` for no news.
fn answer_at(
    targets: &[Watched],
    observed: &[Observed],
    asked: Instant,
    until: Instant,
) -> Instant {
    targets
        .iter()
        .zip(observed)
        .filter(|(watched, observed)| watched.seen.as_ref() != Some(observed))
        .map(|(watched, observed)| match &watched.seen {
            None => asked,
            Some(seen)
                if matches!(watched.target, Target::Checkout(_))
                    && crate::host::checkout_watch::only_untracked_moved(seen, observed) =>
            {
                until.min(asked + UNTRACKED_PACE)
            }
            Some(_) => until.min(asked + PACE),
        })
        .min()
        .unwrap_or(until)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_watch::HOLD;

    /// A log Git ignores has a window read its checkout seldom, and an edit
    /// that comes with it isn't held up by that.
    #[test]
    fn a_checkout_is_told_of_seldom_while_only_untracked_files_change() {
        let asked = Instant::now();
        let answered = |seen: &str, observed: &str| {
            let targets = [Watched {
                target: Target::Checkout("/project".into()),
                seen: Some(Observed::At(seen.into())),
            }];
            let observed = [Observed::At(observed.into())];
            answer_at(&targets, &observed, asked, asked + HOLD) - asked
        };
        assert_eq!(answered("a:1:1", "a:1:9"), UNTRACKED_PACE);
        assert_eq!(answered("a:1:1", "a:2:9"), PACE);
        assert_eq!(answered("a:1:1", "b:1:1"), PACE);
    }

    #[test]
    fn news_is_told_at_once_the_first_time_and_then_at_a_pace() {
        let asked = Instant::now();
        let until = asked + HOLD;
        let at = |version: &str| Observed::At(version.into());
        let answered = |seen: &[Option<Observed>], observed: &[Observed]| {
            let targets: Vec<_> = seen
                .iter()
                .map(|seen| Watched {
                    target: Target::File("/project/log".into()),
                    seen: seen.clone(),
                })
                .collect();
            answer_at(&targets, observed, asked, until) - asked
        };
        assert_eq!(answered(&[Some(at("1"))], &[at("1")]), HOLD);
        assert_eq!(answered(&[Some(at("1"))], &[at("2")]), PACE);
        assert_eq!(
            answered(&[Some(at("1")), None], &[at("2"), Observed::Waiting]),
            Duration::ZERO
        );
        // A checkout that is still being looked at holds nothing up.
        assert_eq!(
            answered(&[Some(Observed::Waiting)], &[Observed::Waiting]),
            HOLD
        );
    }
}
