//! Downloads in the person's panes.
//!
//! Chromium downloads the file itself, in the person's browser context, so
//! the page's cookies, redirects and form posts all apply. Each download
//! waits, before it writes anything, for the UI to say where it goes: a
//! private directory the UI made for it, from which the UI moves the
//! finished file into the person's Downloads folder. The UI hears how each
//! gets on in [`Event::Download`].
//!
//! CEF calls these handlers, and the host handles the UI's requests, on the
//! browser process's UI thread. A call into CEF can call straight back into
//! a handler, so none is made while the downloads are borrowed.

use std::{
    cell::RefCell,
    collections::HashMap,
    path::Path,
    time::{Duration, Instant},
};

use cagents_browser::protocol::{DownloadDecision, DownloadState, Event, MAX_DOWNLOADS, PaneId};
use cef::*;

use crate::{host, links};

/// How often a download under way reports how far it has got.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

enum Stage {
    /// Waiting for the UI's [`DownloadDecision`]. Dropping the callback
    /// unrun cancels the download.
    Asked {
        callback: BeforeDownloadCallback,
        /// The download interrupted before the UI answered, remembered as
        /// `(reason, resumable, callback)` so [`DownloadDecision::Accept`]
        /// reports it once the UI is receiving.
        interrupted: Option<(String, bool, Option<DownloadItemCallback>)>,
    },
    /// Accepted, and being written.
    Writing {
        /// Where the UI asked for it to be written. Chromium calls
        /// [`before`] again when resuming an interrupted download, so we
        /// answer with the same path without asking the UI again.
        path: String,
        /// The latest callback Chromium gave with an update, which cancels
        /// or resumes it.
        callback: Option<DownloadItemCallback>,
        /// When progress was last sent.
        reported: Option<Instant>,
        /// The UI cancelled it before Chromium gave a callback to.
        cancel: bool,
        /// It was interrupted, as the UI was told, and hasn't gone on.
        interrupted: bool,
    },
}

thread_local! {
    /// The person's downloads not yet finished, by pane and Chromium's id.
    static DOWNLOADS: RefCell<HashMap<(PaneId, u32), Stage>> = RefCell::new(HashMap::new());
}

fn with_downloads<R>(f: impl FnOnce(&mut HashMap<(PaneId, u32), Stage>) -> R) -> R {
    DOWNLOADS.with(|downloads| f(&mut downloads.borrow_mut()))
}

/// Whether `pane` currently owns any active or asked download.
pub fn has_active(pane: PaneId) -> bool {
    DOWNLOADS.with(|downloads| downloads.borrow().keys().any(|(of, _)| *of == pane))
}

/// Closes `pane` once it has been retired and its last active download has
/// ended or been cancelled. Must be called outside any `DOWNLOADS` borrow and
/// after emitting the terminal [`Event::Download`] for that download (#8120).
fn maybe_close_retired(pane: PaneId) {
    if host::is_retiring(pane) && !has_active(pane) {
        host::close(pane);
    }
}

fn report(pane: PaneId, id: u32, state: DownloadState) {
    host::send(Event::Download { pane, id, state }, Vec::new());
}

fn text(value: &CefStringUserfree) -> String {
    CefString::from(value).to_string()
}

/// The size Chromium knows, which is negative or zero when the server
/// didn't say.
fn total(item: &DownloadItem) -> Option<u64> {
    u64::try_from(item.total_bytes())
        .ok()
        .filter(|total| *total > 0)
}

fn received(item: &DownloadItem) -> u64 {
    u64::try_from(item.received_bytes()).unwrap_or(0)
}

/// A download began in `pane`: the UI is asked where it goes, and Chromium
/// waits for the answer. Returns whether the host handled it; one beyond
/// [`MAX_DOWNLOADS`] at once is handled by being refused, which the UI
/// tells the person.
pub fn before(
    pane: PaneId,
    item: &DownloadItem,
    suggested: String,
    callback: BeforeDownloadCallback,
) -> bool {
    let id = item.id();
    enum Action {
        Ask,
        Resume(String, BeforeDownloadCallback),
        Cancel(BeforeDownloadCallback),
        Refuse(BeforeDownloadCallback),
    }
    let action = with_downloads(|downloads| {
        if let Some(stage) = downloads.get(&(pane, id)) {
            return match stage {
                Stage::Writing {
                    path,
                    cancel: false,
                    ..
                } => Action::Resume(path.clone(), callback),
                Stage::Writing { cancel: true, .. } | Stage::Asked { .. } => {
                    Action::Cancel(callback)
                }
            };
        }
        // A retired pane exists only to finish downloads already under way;
        // refuse any new download it tries to start before `about:blank` lands.
        if host::is_retiring(pane) {
            return Action::Cancel(callback);
        }
        // Enforce `MAX_DOWNLOADS` across all of a window's panes (including
        // retired panes finishing downloads) so the cap matches its single
        // download strip (#8120).
        let window = links::client_of(pane);
        let under_way = downloads
            .keys()
            .filter(|(other, _)| links::client_of(*other) == window)
            .count();
        if under_way >= MAX_DOWNLOADS {
            return Action::Refuse(callback);
        }
        downloads.insert(
            (pane, id),
            Stage::Asked {
                callback,
                interrupted: None,
            },
        );
        Action::Ask
    });
    match action {
        Action::Resume(path, callback) => {
            callback.cont(Some(&CefString::from(path.as_str())), 0);
            return true;
        }
        Action::Cancel(callback) => {
            drop(callback);
            return true;
        }
        Action::Refuse(callback) => {
            drop(callback);
            report(pane, id, DownloadState::Refused { name: suggested });
            return true;
        }
        Action::Ask => {}
    }
    let url = text(&item.url());
    let original_url = text(&item.original_url());
    report(
        pane,
        id,
        DownloadState::Started {
            name: suggested,
            unasked: host::download_unasked(pane, &original_url, &url),
            url,
            mime: text(&item.mime_type()),
            total: total(item),
        },
    );
    true
}

/// What the person reads when a download stopped for `reason`.
fn interrupted_because(reason: DownloadInterruptReason) -> &'static str {
    type Reason = DownloadInterruptReason;
    match reason {
        Reason::FILE_NO_SPACE => "There isn't enough room on the disk for it.",
        Reason::FILE_BLOCKED | Reason::FILE_VIRUS_INFECTED | Reason::FILE_SECURITY_CHECK_FAILED => {
            "The file was blocked."
        }
        Reason::FILE_ACCESS_DENIED
        | Reason::FILE_FAILED
        | Reason::FILE_NAME_TOO_LONG
        | Reason::FILE_TOO_LARGE
        | Reason::FILE_TRANSIENT_ERROR
        | Reason::FILE_HASH_MISMATCH
        | Reason::FILE_SAME_AS_SOURCE => "The file couldn't be written.",
        Reason::FILE_TOO_SHORT | Reason::SERVER_CONTENT_LENGTH_MISMATCH => {
            "The download stopped before the whole file arrived."
        }
        Reason::NETWORK_TIMEOUT => "The server stopped answering.",
        Reason::NETWORK_DISCONNECTED => "The computer went offline.",
        Reason::NETWORK_FAILED | Reason::NETWORK_SERVER_DOWN | Reason::NETWORK_INVALID_REQUEST => {
            "The connection failed."
        }
        Reason::SERVER_UNAUTHORIZED => "The site asks you to sign in first.",
        Reason::SERVER_FORBIDDEN => "The site refused the download.",
        Reason::SERVER_BAD_CONTENT => "The site doesn't have this file.",
        Reason::SERVER_CERT_PROBLEM => "The site's certificate isn't valid.",
        Reason::SERVER_CROSS_ORIGIN_REDIRECT => "The site redirected the download elsewhere.",
        Reason::USER_CANCELED => "The download was cancelled.",
        Reason::USER_SHUTDOWN | Reason::CRASH => "The browser stopped.",
        _ => "The site failed to send the file.",
    }
}

/// Whether Chromium can resume a download stopped for `reason`. Only
/// transient network, server, truncated-transfer, and filesystem errors are
/// allowlisted; permanent, security, restart-only (`FILE_FAILED`,
/// `FILE_ACCESS_DENIED`, `FILE_NAME_TOO_LONG`, `FILE_TOO_LARGE`,
/// `FILE_HASH_MISMATCH`, `FILE_SAME_AS_SOURCE`, `FILE_TOO_SHORT`,
/// `SERVER_NO_RANGE`), user/crash stops, and unknown future reasons transition
/// straight to [`DownloadState::Failed`] so the UI offers "Try again" and
/// releases the [`MAX_DOWNLOADS`] slot rather than leaving a stuck "Resume"
/// row (#8120).
fn is_resumable_interruption(reason: DownloadInterruptReason) -> bool {
    type Reason = DownloadInterruptReason;
    matches!(
        reason,
        Reason::NETWORK_FAILED
            | Reason::NETWORK_TIMEOUT
            | Reason::NETWORK_DISCONNECTED
            | Reason::NETWORK_SERVER_DOWN
            | Reason::SERVER_FAILED
            | Reason::SERVER_UNREACHABLE
            | Reason::SERVER_CONTENT_LENGTH_MISMATCH
            | Reason::FILE_NO_SPACE
            | Reason::FILE_TRANSIENT_ERROR
    )
}

/// Chromium updated a download of `pane`'s: progress is passed on at most
/// every [`PROGRESS_INTERVAL`], and its interruption and end at once.
///
/// A resumable interruption isn't its end: Chromium keeps what it has and goes
/// on by itself after a transient network or file error, a few times, and the
/// person may resume it, so it stays the pane's until it completes or is
/// cancelled. Permanent failures end immediately as [`DownloadState::Failed`].
pub fn updated(pane: PaneId, item: &DownloadItem, callback: Option<DownloadItemCallback>) {
    let id = item.id();
    let ended = item.is_complete() == 1 || item.is_canceled() == 1;
    let interrupted = item.is_interrupted() == 1;
    let reason = interrupted.then(|| item.interrupt_reason());
    let resumable = reason.is_some_and(is_resumable_interruption);
    enum Next {
        Nothing,
        Progress,
        Interrupted,
        Failed(String, Option<DownloadItemCallback>),
        Cancel(DownloadItemCallback),
        Ended,
    }
    let next = with_downloads(|downloads| {
        let Some(stage) = downloads.get_mut(&(pane, id)) else {
            // Not one of the person's, or not yet asked about.
            return Next::Nothing;
        };
        if ended {
            downloads.remove(&(pane, id));
            return Next::Ended;
        }
        let Stage::Writing {
            callback: kept,
            reported,
            cancel,
            interrupted: was_interrupted,
            ..
        } = stage
        else {
            if let Stage::Asked {
                interrupted: recorded,
                ..
            } = stage
            {
                if let Some(reason) = reason {
                    *recorded = Some((interrupted_because(reason).to_owned(), resumable, callback));
                } else {
                    *recorded = None;
                }
            }
            return Next::Nothing;
        };
        if *cancel {
            if let Some(callback) = callback {
                return Next::Cancel(callback);
            }
            if reason.is_some() {
                let callback = match downloads.remove(&(pane, id)) {
                    Some(Stage::Writing { callback, .. }) => callback,
                    _ => None,
                };
                return Next::Failed("The download was cancelled.".to_owned(), callback);
            }
            return Next::Nothing;
        }
        if let Some(callback) = callback {
            *kept = Some(callback);
        }
        if let Some(reason) = reason {
            if !resumable {
                let callback = match downloads.remove(&(pane, id)) {
                    Some(Stage::Writing { callback, .. }) => callback,
                    _ => None,
                };
                return Next::Failed(interrupted_because(reason).to_owned(), callback);
            }
            return if std::mem::replace(was_interrupted, true) {
                Next::Nothing
            } else {
                Next::Interrupted
            };
        }
        // One that goes on again says so at once.
        if !std::mem::take(was_interrupted)
            && reported.is_some_and(|at| at.elapsed() < PROGRESS_INTERVAL)
        {
            return Next::Nothing;
        }
        *reported = Some(Instant::now());
        Next::Progress
    });
    let mut removed = false;
    let state = match next {
        Next::Nothing => return,
        Next::Cancel(callback) => {
            callback.cancel();
            return;
        }
        Next::Progress => DownloadState::Progress {
            received: received(item),
            total: total(item),
        },
        Next::Interrupted => DownloadState::Interrupted {
            reason: interrupted_because(item.interrupt_reason()).to_owned(),
        },
        Next::Failed(reason, callback) => {
            if let Some(callback) = callback {
                callback.cancel();
            }
            removed = true;
            DownloadState::Failed { reason }
        }
        Next::Ended if item.is_complete() == 1 => {
            removed = true;
            DownloadState::Done {
                path: text(&item.full_path()),
                bytes: received(item),
            }
        }
        Next::Ended => {
            removed = true;
            DownloadState::Failed {
                reason: "The download was cancelled.".to_owned(),
            }
        }
    };
    report(pane, id, state);
    if removed {
        maybe_close_retired(pane);
    }
}

/// The UI's [`DownloadDecision`] for download `id` of `pane`.
pub fn decide(pane: PaneId, id: u32, decision: DownloadDecision) {
    match decision {
        DownloadDecision::Accept { path } => {
            let asked = with_downloads(|downloads| match downloads.remove(&(pane, id)) {
                Some(Stage::Asked {
                    callback,
                    interrupted,
                }) => Some((callback, interrupted)),
                Some(stage) => {
                    downloads.insert((pane, id), stage);
                    None
                }
                None => None,
            });
            let Some((callback, pre_interrupted)) = asked else {
                return;
            };
            // The UI names a file of its own private directory.
            let target = Path::new(&path);
            if !target.is_absolute() || target.file_name().is_none() {
                drop(callback);
                report(
                    pane,
                    id,
                    DownloadState::Failed {
                        reason: "The file couldn't be written.".to_owned(),
                    },
                );
                maybe_close_retired(pane);
                return;
            }
            let (reason, item_callback) = match pre_interrupted {
                Some((reason, false, item_callback)) => {
                    drop(callback);
                    if let Some(item_callback) = item_callback {
                        item_callback.cancel();
                    }
                    report(pane, id, DownloadState::Failed { reason });
                    maybe_close_retired(pane);
                    return;
                }
                Some((reason, true, item_callback)) => (Some(reason), item_callback),
                None => (None, None),
            };
            with_downloads(|downloads| {
                downloads.insert(
                    (pane, id),
                    Stage::Writing {
                        path: path.clone(),
                        callback: item_callback,
                        reported: None,
                        cancel: false,
                        interrupted: reason.is_some(),
                    },
                )
            });
            callback.cont(Some(&CefString::from(path.as_str())), 0);
            if let Some(reason) = reason {
                let still_interrupted = with_downloads(|downloads| {
                    matches!(
                        downloads.get(&(pane, id)),
                        Some(Stage::Writing {
                            interrupted: true,
                            ..
                        })
                    )
                });
                if still_interrupted {
                    report(pane, id, DownloadState::Interrupted { reason });
                }
            }
        }
        DownloadDecision::Resume => {
            let resume = with_downloads(|downloads| match downloads.get_mut(&(pane, id)) {
                Some(Stage::Writing {
                    callback: Some(callback),
                    interrupted,
                    ..
                }) if *interrupted => {
                    *interrupted = false;
                    Some(callback.clone())
                }
                _ => None,
            });
            if let Some(callback) = resume {
                callback.resume();
            }
        }
        DownloadDecision::Cancel => {
            enum CancelAction {
                Active(DownloadItemCallback),
                Interrupted(Option<DownloadItemCallback>),
                Asked(
                    BeforeDownloadCallback,
                    Option<(String, bool, Option<DownloadItemCallback>)>,
                ),
                Deferred,
            }
            let action = with_downloads(|downloads| match downloads.get_mut(&(pane, id)) {
                Some(Stage::Writing {
                    interrupted: true, ..
                }) => match downloads.remove(&(pane, id)) {
                    Some(Stage::Writing { callback, .. }) => CancelAction::Interrupted(callback),
                    _ => CancelAction::Deferred,
                },
                Some(Stage::Writing {
                    callback, cancel, ..
                }) => {
                    *cancel = true;
                    match callback.take() {
                        Some(callback) => CancelAction::Active(callback),
                        None => CancelAction::Deferred,
                    }
                }
                Some(Stage::Asked { .. }) => match downloads.remove(&(pane, id)) {
                    Some(Stage::Asked {
                        callback,
                        interrupted,
                    }) => CancelAction::Asked(callback, interrupted),
                    _ => CancelAction::Deferred,
                },
                None => CancelAction::Deferred,
            });
            match action {
                CancelAction::Active(callback) => callback.cancel(),
                CancelAction::Interrupted(callback) => {
                    if let Some(callback) = callback {
                        callback.cancel();
                    }
                    report(
                        pane,
                        id,
                        DownloadState::Failed {
                            reason: "The download was cancelled.".to_owned(),
                        },
                    );
                    maybe_close_retired(pane);
                }
                // Unrun, it cancels the download before it writes; drop any
                // pre-interrupted item callback outside the `DOWNLOADS` borrow.
                CancelAction::Asked(callback, interrupted) => {
                    drop(callback);
                    if let Some((_, _, Some(item_callback))) = interrupted {
                        item_callback.cancel();
                    }
                    maybe_close_retired(pane);
                }
                CancelAction::Deferred => {}
            }
        }
    }
}

/// `pane`'s browser is closing: its downloads stop with it. Chromium would
/// otherwise go on writing them unheard, as no handler hears of a closed
/// browser's downloads.
pub fn pane_closing(pane: PaneId) {
    let stages: Vec<Stage> = with_downloads(|downloads| {
        let ids: Vec<_> = downloads
            .keys()
            .filter(|(of, _)| *of == pane)
            .copied()
            .collect();
        ids.into_iter()
            .filter_map(|key| downloads.remove(&key))
            .collect()
    });
    for stage in stages {
        match stage {
            Stage::Asked { callback, .. } => drop(callback),
            Stage::Writing {
                callback: Some(callback),
                ..
            } => callback.cancel(),
            Stage::Writing { callback: None, .. } => {
                eprintln!(
                    "cagents-browser: a closing pane's download had nothing to cancel it with"
                );
            }
        }
    }
}

/// Drops any remaining download callbacks before `cef::shutdown()`.
pub fn stop() {
    let stages: Vec<Stage> =
        with_downloads(|downloads| downloads.drain().map(|(_, s)| s).collect());
    drop(stages);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_allowlisted_transient_interruptions_are_resumable() {
        type Reason = DownloadInterruptReason;
        for non_resumable in [
            Reason::NONE,
            Reason::SERVER_FORBIDDEN,
            Reason::SERVER_BAD_CONTENT,
            Reason::SERVER_UNAUTHORIZED,
            Reason::SERVER_CERT_PROBLEM,
            Reason::SERVER_NO_RANGE,
            Reason::SERVER_CROSS_ORIGIN_REDIRECT,
            Reason::FILE_FAILED,
            Reason::FILE_ACCESS_DENIED,
            Reason::FILE_NAME_TOO_LONG,
            Reason::FILE_TOO_LARGE,
            Reason::FILE_BLOCKED,
            Reason::FILE_VIRUS_INFECTED,
            Reason::FILE_SECURITY_CHECK_FAILED,
            Reason::FILE_TOO_SHORT,
            Reason::FILE_HASH_MISMATCH,
            Reason::FILE_SAME_AS_SOURCE,
            Reason::NETWORK_INVALID_REQUEST,
            Reason::USER_CANCELED,
            Reason::USER_SHUTDOWN,
            Reason::CRASH,
        ] {
            assert!(
                !is_resumable_interruption(non_resumable),
                "{non_resumable:?} should fail directly instead of offering Resume"
            );
        }
        for resumable in [
            Reason::NETWORK_TIMEOUT,
            Reason::NETWORK_DISCONNECTED,
            Reason::NETWORK_FAILED,
            Reason::NETWORK_SERVER_DOWN,
            Reason::SERVER_FAILED,
            Reason::SERVER_UNREACHABLE,
            Reason::SERVER_CONTENT_LENGTH_MISMATCH,
            Reason::FILE_NO_SPACE,
            Reason::FILE_TRANSIENT_ERROR,
        ] {
            assert!(
                is_resumable_interruption(resumable),
                "{resumable:?} should remain resumable"
            );
        }
    }
}
