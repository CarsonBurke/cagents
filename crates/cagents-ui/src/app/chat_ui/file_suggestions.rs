use cagents_source_control::DeviceMentionFailure;
use std::borrow::Cow;
use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::process::Command;

use super::completion;
use crate::repository::{
    MentionFilesDigest, MentionFilesRead, MentionFilesUnavailable, mention_files_failure,
    mention_paths,
};

/// What a device's answer means for the composer.
fn device_result(read: MentionFilesRead) -> Result<ReadResult, ReadError> {
    let reason = match read {
        MentionFilesRead::Unchanged => return Ok(ReadResult::Unchanged),
        MentionFilesRead::Listed { paths, digest } => {
            return Ok(ReadResult::Listed(paths.into(), Some(digest)));
        }
        MentionFilesRead::Unavailable(MentionFilesUnavailable::NotRepository) => {
            Failure::NotRepository
        }
        MentionFilesRead::Unavailable(MentionFilesUnavailable::CheckoutMissing) => {
            Failure::CheckoutUnavailable
        }
        MentionFilesRead::Unavailable(MentionFilesUnavailable::TooLarge) => Failure::TooLarge,
    };
    Err(ReadError {
        reason,
        detail: format!("the device answered {reason:?}"),
    })
}

/// Recheck on composer input so even checkouts without file watches stay
/// current, while a burst of typing shares one listing.
const MAX_AGE: Duration = Duration::from_secs(2);
/// A device's listing comes over its connection, so a device window
/// rechecks less often; an unchanged listing answers with no paths.
const DEVICE_MAX_AGE: Duration = Duration::from_secs(10);
const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(250);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// The allocation distinguishes one read from a later retry of the same
/// checkout. A device window's
/// read carries the digest of the listing it holds.
#[derive(Debug, Clone)]
pub struct Request(Arc<PathBuf>, Option<MentionFilesDigest>);

#[derive(Clone)]
pub enum ReadResult {
    Unchanged,
    /// The paths, and the device's digest of them in a device window.
    Listed(Arc<[String]>, Option<MentionFilesDigest>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    NotRepository,
    TimedOut,
    DeviceTimedOut,
    GitUnavailable,
    CheckoutUnavailable,
    ListingFailed,
    /// The listing is too large to send from a device.
    TooLarge,
    /// The device couldn't be asked, or couldn't answer.
    DeviceUnavailable,
    /// The conversation is on another device than the window's primary,
    /// whose checkout the window doesn't list yet.
    Elsewhere,
}

#[derive(Debug, Clone)]
pub struct ReadError {
    reason: Failure,
    detail: String,
}

impl Failure {
    fn message(self) -> &'static str {
        match self {
            Self::NotRepository => "File suggestions need a Git repository",
            Self::TimedOut => "Git took too long to list files",
            Self::DeviceTimedOut => "The device took too long to return the file list",
            Self::GitUnavailable => "Could not start Git to list files",
            Self::CheckoutUnavailable => "Git could not open the working folder",
            Self::ListingFailed => "Git could not list files in the working folder",
            Self::TooLarge => "This checkout has too many files to suggest from the device",
            Self::DeviceUnavailable => "Couldn't get the file list from the device",
            // Said with the computer's name; see `State::failure_message`.
            Self::Elsewhere => "File suggestions aren't available yet in this window for this chat",
        }
    }
}

impl Request {
    fn command(&self) -> Command {
        let mut git = Command::new("git");
        // Git enters the checkout after exec, so a stalled mount is covered
        // by the read deadline as well as a stall during the listing itself.
        git.env("LC_ALL", "C")
            .arg("-C")
            .arg(&*self.0)
            .args(crate::repository::git_read::ANYWHERE)
            .args(crate::repository::MENTION_FILES_ARGUMENTS);
        git
    }

    pub(super) async fn read(
        &self,
        previous: Option<Arc<[String]>>,
    ) -> Result<ReadResult, ReadError> {
        if crate::device::is_remote() {
            return self.read_device().await;
        }
        Self::read_with(&mut self.command(), previous).await
    }

    /// A device window's conversation works in a checkout on the device, so
    /// the device's Git lists it. The device answers why a listing can't be
    /// had as a value, and an idle checkout's listing as unchanged.
    async fn read_device(&self) -> Result<ReadResult, ReadError> {
        let checkout = self.0.clone();
        let previous = self.1;
        let deadline = Instant::now() + crate::control::DEVICE_OPERATION_DEADLINE;
        // Leave the read pending until its transport has returned and no
        // longer holds a connection on which it could send this request.
        match tokio::task::spawn_blocking(move || {
            cagents_source_control::read_device_mention_files(
                (*checkout).clone(),
                previous,
                deadline,
            )
        })
        .await
        {
            Err(error) => Err(ReadError {
                reason: Failure::DeviceUnavailable,
                detail: error.to_string(),
            }),
            Ok(Err(DeviceMentionFailure::TimedOut)) => Err(ReadError {
                reason: Failure::DeviceTimedOut,
                detail: "the device's file listing timed out".into(),
            }),
            Ok(Err(DeviceMentionFailure::Failed(error))) => Err(ReadError {
                reason: Failure::DeviceUnavailable,
                detail: error,
            }),
            Ok(Ok(read)) => device_result(read),
        }
    }

    async fn read_with(
        git: &mut Command,
        previous: Option<Arc<[String]>>,
    ) -> Result<ReadResult, ReadError> {
        let output = read_output(git, READ_TIMEOUT)
            .await
            .map_err(|error| ReadError {
                reason: if error.kind() == io::ErrorKind::TimedOut {
                    Failure::TimedOut
                } else {
                    Failure::GitUnavailable
                },
                detail: error.to_string(),
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let reason = match mention_files_failure(output.status.code(), &output.stderr) {
                Some(MentionFilesUnavailable::NotRepository) => Failure::NotRepository,
                Some(MentionFilesUnavailable::CheckoutMissing) => Failure::CheckoutUnavailable,
                Some(MentionFilesUnavailable::TooLarge) | None => Failure::ListingFailed,
            };
            return Err(ReadError {
                reason,
                detail: format!(
                    "git ls-files exited with {}: {}",
                    output.status,
                    stderr.trim()
                ),
            });
        }
        tokio::task::spawn_blocking(move || {
            let paths = mention_paths(&output.stdout);
            if previous.as_deref() == Some(paths.as_slice()) {
                ReadResult::Unchanged
            } else {
                ReadResult::Listed(paths.into(), None)
            }
        })
        .await
        .map_err(|error| ReadError {
            reason: Failure::ListingFailed,
            detail: error.to_string(),
        })
    }
}

async fn read_output(command: &mut Command, timeout: Duration) -> io::Result<Output> {
    tokio::time::timeout(timeout, command.kill_on_drop(true).output())
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "git ls-files timed out"))?
}

struct Listing {
    paths: Arc<[String]>,
    matches: RefCell<Option<(String, Vec<usize>)>>,
}

struct Finished {
    checkout: Arc<PathBuf>,
    refresh_at: Instant,
    next_retry_delay: Duration,
    listing: Option<Listing>,
    /// The device's digest of [`Self::listing`], in a device window.
    digest: Option<MentionFilesDigest>,
    failure: Option<Failure>,
}

struct Pending {
    request: Request,
    // The device can answer Unchanged after switching panes discarded
    // the displayed listing. Keep the base that this read compared against.
    previous: Option<Arc<[String]>>,
}

#[derive(Default)]
pub(super) struct State {
    finished: Option<Finished>,
    pending: Vec<Pending>,
    /// The computer named by a [`Failure::Elsewhere`], as the window calls
    /// it.
    elsewhere: String,
}

impl State {
    pub(super) fn clear(&mut self) {
        self.finished = None;
        self.pending.clear();
    }

    /// Say that `checkout`, on `on`, another computer than the window's
    /// primary, has no suggestions, without listing it here: this
    /// computer's Git would list the primary's checkout at that path.
    pub(super) fn refuse_elsewhere(&mut self, checkout: &Path, on: String) {
        self.pending.clear();
        self.elsewhere = on;
        self.finished = Some(Finished {
            checkout: Arc::new(checkout.to_owned()),
            refresh_at: Instant::now() + MAX_RETRY_DELAY,
            next_retry_delay: MAX_RETRY_DELAY,
            listing: None,
            digest: None,
            failure: Some(Failure::Elsewhere),
        });
    }

    pub(super) fn hide(&mut self) {
        self.finished = None;
    }

    fn take_pending(&mut self, request: &Request) -> Option<Pending> {
        let index = self
            .pending
            .iter()
            .position(|pending| Arc::ptr_eq(&pending.request.0, &request.0))?;
        Some(self.pending.swap_remove(index))
    }

    pub(super) fn discard_answer(&mut self, request: &Request) {
        self.take_pending(request);
    }

    #[cfg(test)]
    pub(super) fn is_reading(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(super) fn begin(&mut self, checkout: &Path, now: Instant, opened: bool) -> Option<Request> {
        if self
            .finished
            .as_ref()
            .is_some_and(|finished| *finished.checkout != checkout)
        {
            self.finished = None;
        }
        if self
            .pending
            .iter()
            .any(|pending| *pending.request.0 == checkout)
        {
            return None;
        }
        if let Some(finished) = &mut self.finished {
            // Reopening a failed mention is a chance to discover `git init`.
            // More letters in the same mention cannot restart that probe. A
            // listing that timed out keeps its backoff: each new mention
            // would otherwise restart a scan that already took the deadline.
            // Nor does it rescan a listing too large to send.
            if opened
                && finished.failure.is_some_and(|failure| {
                    !matches!(
                        failure,
                        Failure::TimedOut | Failure::DeviceTimedOut | Failure::TooLarge
                    )
                })
            {
                finished.next_retry_delay = INITIAL_RETRY_DELAY;
            } else if finished.failure == Some(Failure::NotRepository) || now < finished.refresh_at
            {
                return None;
            }
        }
        let previous = self.paths(checkout);
        let digest = previous
            .as_ref()
            .and_then(|_| self.finished(checkout)?.digest);
        let request = Request(Arc::new(checkout.to_owned()), digest);
        self.pending.push(Pending {
            request: request.clone(),
            previous,
        });
        Some(request)
    }

    pub(super) fn finish(
        &mut self,
        checkout: &Path,
        request: Request,
        result: Result<ReadResult, ReadError>,
        now: Instant,
    ) -> bool {
        let Some(pending) = self.take_pending(&request) else {
            return false;
        };
        if *request.0 != checkout {
            return false;
        }
        if self
            .finished
            .as_ref()
            .is_some_and(|finished| *finished.checkout != checkout)
        {
            self.finished = None;
        }
        let finished = self.finished.get_or_insert(Finished {
            checkout: request.0,
            refresh_at: now,
            next_retry_delay: INITIAL_RETRY_DELAY,
            listing: None,
            digest: None,
            failure: None,
        });
        finished.failure = result.as_ref().err().map(|error| error.reason);
        let delay = if finished.failure.is_none() {
            finished.next_retry_delay = INITIAL_RETRY_DELAY;
            if crate::device::is_remote() {
                DEVICE_MAX_AGE
            } else {
                MAX_AGE
            }
        } else if finished.failure == Some(Failure::TooLarge) {
            // Its size won't change with the next keystroke.
            MAX_RETRY_DELAY
        } else {
            let delay = finished.next_retry_delay;
            finished.next_retry_delay = (delay * 2).min(MAX_RETRY_DELAY);
            delay
        };
        finished.refresh_at = now + delay;
        let previous = pending
            .previous
            .filter(|_| finished.listing.is_none())
            .map(|paths| (paths, request.1));
        let listing = match result {
            Ok(ReadResult::Listed(paths, digest)) => Some((paths, digest)),
            Ok(ReadResult::Unchanged) => previous,
            Err(error) => {
                tracing::debug!(?checkout, error = %error.detail, "Could not list files for composer suggestions");
                if error.reason == Failure::NotRepository {
                    finished.listing = None;
                    finished.digest = None;
                    None
                } else {
                    previous
                }
            }
        };
        let Some((paths, digest)) = listing else {
            return false;
        };
        finished.digest = digest;
        finished.listing = Some(Listing {
            paths,
            matches: RefCell::default(),
        });
        true
    }

    fn finished(&self, checkout: &Path) -> Option<&Finished> {
        self.finished
            .as_ref()
            .filter(|finished| *finished.checkout == checkout)
    }

    pub(super) fn failure_message(&self, checkout: &Path) -> Option<Cow<'static, str>> {
        let finished = self.finished(checkout)?;
        let failure = finished.failure?;
        if finished.listing.is_some()
            || self
                .pending
                .iter()
                .any(|pending| pending.request.0.as_path() == checkout)
        {
            return None;
        }
        Some(match failure {
            Failure::Elsewhere => format!(
                "File suggestions aren't available yet in this window for a chat on {}",
                self.elsewhere
            )
            .into(),
            failure => failure.message().into(),
        })
    }

    fn listing(&self, checkout: &Path) -> Option<&Listing> {
        self.finished(checkout)?.listing.as_ref()
    }

    pub(super) fn paths(&self, checkout: &Path) -> Option<Arc<[String]>> {
        self.listing(checkout).map(|listing| listing.paths.clone())
    }

    pub(super) fn candidates(
        &self,
        checkout: &Path,
        query: &str,
    ) -> Vec<completion::Candidate<'_>> {
        let Some(listing) = self.listing(checkout) else {
            return Vec::new();
        };
        let mut matches = listing.matches.borrow_mut();
        if matches
            .as_ref()
            .is_none_or(|(previous, _)| previous != query)
        {
            *matches = Some((
                query.to_owned(),
                completion::file_matches(&listing.paths, query),
            ));
        }
        let (_, indices) = matches.as_ref().unwrap();
        completion::file_candidates(&listing.paths, indices)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Provider;
    use crate::app::chat_ui::{self, Action, Target};
    use crate::app::{Message, Task};
    use cosmic::iced::{self, futures::StreamExt};
    use cosmic::widget::text_editor;
    use std::process::Command;

    fn git(checkout: &Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(checkout)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn a_listing_only_reads_the_working_directory() {
        use crate::repository::git_read::ANYWHERE;
        let request = Request(Arc::new("/checkout".into()), None);
        let command = request.command();
        let arguments = command.as_std().get_args().collect::<Vec<_>>();
        assert_eq!(arguments[..2], ["-C", "/checkout"]);
        assert_eq!(arguments[2..2 + ANYWHERE.len()], ANYWHERE);
    }

    fn rows<'a>(state: &'a State, checkout: &Path, query: &str) -> Vec<&'a str> {
        state
            .candidates(checkout, query)
            .into_iter()
            .map(|row| row.name)
            .collect()
    }

    fn listed<const N: usize>(paths: [&str; N]) -> ReadResult {
        ReadResult::Listed(Arc::new(paths.map(str::to_owned)), None)
    }

    fn listing_failed() -> Result<ReadResult, ReadError> {
        Err(ReadError {
            reason: Failure::ListingFailed,
            detail: "listing failed".into(),
        })
    }

    #[test]
    fn a_devices_answer_names_its_reason_and_carries_its_digest() {
        use crate::repository::{MentionFilesDigest, MentionFilesRead, MentionFilesUnavailable};
        let checkout = Path::new("/device/checkout");
        let now = Instant::now();
        let mut state = State::default();
        let digest = MentionFilesDigest::of(b"src/a.rs\0");
        let request = state.begin(checkout, now, true).unwrap();
        assert_eq!(request.1, None, "a first read has nothing to compare with");
        let listed = device_result(MentionFilesRead::Listed {
            paths: vec!["src/a.rs".into()],
            digest,
        });
        assert!(state.finish(checkout, request, listed, now));
        assert_eq!(rows(&state, checkout, "a"), ["src/a.rs"]);
        let request = state.begin(checkout, now + MAX_AGE * 10, false).unwrap();
        assert_eq!(
            request.1,
            Some(digest),
            "a refresh names the listing it holds"
        );
        assert!(!state.finish(
            checkout,
            request,
            device_result(MentionFilesRead::Unchanged),
            now
        ));
        assert_eq!(rows(&state, checkout, "a"), ["src/a.rs"]);

        for (reason, failure, message) in [
            (
                MentionFilesUnavailable::NotRepository,
                Failure::NotRepository,
                "File suggestions need a Git repository",
            ),
            (
                MentionFilesUnavailable::CheckoutMissing,
                Failure::CheckoutUnavailable,
                "Git could not open the working folder",
            ),
            (
                MentionFilesUnavailable::TooLarge,
                Failure::TooLarge,
                "This checkout has too many files to suggest from the device",
            ),
        ] {
            let result = device_result(MentionFilesRead::Unavailable(reason));
            assert!(matches!(&result, Err(error) if error.reason == failure));
            let mut state = State::default();
            let request = state.begin(checkout, now, true).unwrap();
            state.finish(checkout, request, result, now);
            assert_eq!(state.failure_message(checkout).as_deref(), Some(message));
        }

        // A listing too large to send isn't asked for again by each mention.
        let mut state = State::default();
        let request = state.begin(checkout, now, true).unwrap();
        let too_large = device_result(MentionFilesRead::Unavailable(
            MentionFilesUnavailable::TooLarge,
        ));
        state.finish(checkout, request, too_large, now);
        assert!(
            state
                .begin(checkout, now + Duration::from_secs(1), true)
                .is_none()
        );
        assert!(state.begin(checkout, now + MAX_RETRY_DELAY, true).is_some());
    }

    #[tokio::test]
    async fn only_reopening_a_mention_retries_a_plain_folder() {
        let directory = tempfile::tempdir().unwrap();
        let ceiling = directory.path().canonicalize().unwrap();
        git(&ceiling, &["init"]);
        let checkout = &ceiling.join("checkout");
        std::fs::create_dir(checkout).unwrap();
        let now = Instant::now();
        let mut state = State::default();
        let failed = state.begin(checkout, now, false).unwrap();
        let mut command = failed.command();
        command.env("GIT_CEILING_DIRECTORIES", &ceiling);
        let result = Request::read_with(&mut command, None).await;
        assert!(matches!(&result, Err(error) if error.reason == Failure::NotRepository));
        let completed = now + Duration::from_secs(2);
        state.finish(checkout, failed, result, completed);
        assert_eq!(
            state.failure_message(checkout).as_deref(),
            Some("File suggestions need a Git repository")
        );
        assert!(
            state
                .begin(checkout, completed + MAX_RETRY_DELAY, false)
                .is_none()
        );

        git(checkout, &["init"]);
        let request = state
            .begin(checkout, completed, true)
            .expect("a new mention retries immediately");
        assert!(state.begin(checkout, completed, true).is_none());
        assert_eq!(state.failure_message(checkout), None);
        let result = request.read(None).await;
        assert!(matches!(&result, Ok(ReadResult::Listed(paths, None)) if paths.is_empty()));
        state.finish(checkout, request, result, completed);
        assert_eq!(state.failure_message(checkout), None);
        assert!(
            state
                .begin(checkout, completed + INITIAL_RETRY_DELAY, true)
                .is_none()
        );
        assert!(state.begin(checkout, completed + MAX_AGE, false).is_some());
    }

    #[tokio::test]
    async fn a_missing_working_directory_is_a_retryable_git_error() {
        let directory = tempfile::tempdir().unwrap();
        let checkout = &directory.path().join("missing");
        let now = Instant::now();
        let mut state = State::default();
        let request = state.begin(checkout, now, true).unwrap();
        let result = request.read(None).await;
        assert!(matches!(&result, Err(error) if error.reason == Failure::CheckoutUnavailable));
        state.finish(checkout, request, result, now);
        assert_eq!(
            state.failure_message(checkout).as_deref(),
            Some("Git could not open the working folder")
        );
        assert!(
            state
                .begin(checkout, now + INITIAL_RETRY_DELAY, false)
                .is_some()
        );
    }

    #[test]
    fn repeated_failures_double_the_retry_delay_up_to_thirty_seconds() {
        let checkout = Path::new("/checkout");
        let mut state = State::default();
        let mut now = Instant::now();
        let mut request = state.begin(checkout, now, false).unwrap();

        for millis in [250, 500, 1000, 2000, 4000, 8000, 16000, 30000, 30000] {
            state.finish(checkout, request, listing_failed(), now);
            assert!(state.begin(checkout, now, false).is_none());
            assert!(
                state
                    .begin(checkout, now + Duration::from_millis(millis - 1), false)
                    .is_none()
            );
            now += Duration::from_millis(millis);
            request = state.begin(checkout, now, false).unwrap();
        }
        state.finish(checkout, request, listing_failed(), now);
        let request = state.begin(checkout, now, true).unwrap();
        state.finish(checkout, request, listing_failed(), now);
        assert!(state.begin(checkout, now, false).is_none());
        assert!(
            state
                .begin(checkout, now + INITIAL_RETRY_DELAY, false)
                .is_some()
        );
    }

    #[test]
    fn a_new_mention_does_not_restart_a_timed_out_listing() {
        let checkout = Path::new("/checkout");
        for (reason, message) in [
            (Failure::TimedOut, "Git took too long to list files"),
            (
                Failure::DeviceTimedOut,
                "The device took too long to return the file list",
            ),
        ] {
            let mut state = State::default();
            let now = Instant::now();
            let request = state.begin(checkout, now, true).unwrap();
            let timed_out = Err(ReadError {
                reason,
                detail: "timed out".into(),
            });
            state.finish(checkout, request, timed_out, now);
            assert_eq!(state.failure_message(checkout).as_deref(), Some(message));
            assert!(state.begin(checkout, now, true).is_none());
            assert!(
                state
                    .begin(checkout, now + INITIAL_RETRY_DELAY, true)
                    .is_some()
            );
        }
    }

    #[test]
    fn device_retry_waits_for_the_transport_result_and_keeps_the_previous_listing() {
        let checkout = Path::new("/device/checkout");
        let digest = MentionFilesDigest::of(b"src/a.rs\0");
        let mut state = State::default();
        let now = Instant::now();
        let initial = state.begin(checkout, now, false).unwrap();
        state.finish(
            checkout,
            initial,
            device_result(MentionFilesRead::Listed {
                paths: vec!["src/a.rs".into()],
                digest,
            }),
            now,
        );

        let refresh = now + DEVICE_MAX_AGE;
        let request = state.begin(checkout, refresh, false).unwrap();
        let completed = refresh + crate::control::DEVICE_OPERATION_DEADLINE;
        assert!(state.begin(checkout, completed, true).is_none());
        assert_eq!(rows(&state, checkout, "a"), ["src/a.rs"]);

        state.hide();
        assert!(state.begin(checkout, completed, true).is_none());
        state.finish(
            checkout,
            request,
            Err(ReadError {
                reason: Failure::DeviceTimedOut,
                detail: "the device's file listing timed out".into(),
            }),
            completed,
        );
        assert_eq!(rows(&state, checkout, "a"), ["src/a.rs"]);
        assert!(state.begin(checkout, completed, true).is_none());
        let retry = state
            .begin(checkout, completed + INITIAL_RETRY_DELAY, true)
            .unwrap();
        assert_eq!(retry.1, Some(digest));
    }

    #[test]
    fn successful_refresh_resets_the_failure_delay_even_when_paths_are_unchanged() {
        let checkout = Path::new("/checkout");
        for recovered in [listed(["new.txt"]), ReadResult::Unchanged] {
            let mut state = State::default();
            let mut now = Instant::now();
            let initial = state.begin(checkout, now, false).unwrap();
            state.finish(checkout, initial, Ok(listed(["old.txt"])), now);
            now += MAX_AGE;

            for delay in [INITIAL_RETRY_DELAY, INITIAL_RETRY_DELAY * 2] {
                let request = state.begin(checkout, now, false).unwrap();
                state.finish(checkout, request, listing_failed(), now);
                now += delay;
            }
            let request = state.begin(checkout, now, false).unwrap();
            state.finish(checkout, request, Ok(recovered), now);
            assert!(
                state
                    .begin(checkout, now + MAX_AGE - Duration::from_millis(1), false)
                    .is_none()
            );

            now += MAX_AGE;
            let request = state.begin(checkout, now, false).unwrap();
            state.finish(checkout, request, listing_failed(), now);
            assert!(
                state
                    .begin(checkout, now + INITIAL_RETRY_DELAY, false)
                    .is_some()
            );
        }
    }

    #[test]
    fn a_different_checkout_retries_at_the_initial_delay() {
        let mut state = State::default();
        let now = Instant::now();
        let first = Path::new("/checkout");
        let other = Path::new("/linked-worktree");

        let request = state.begin(first, now, false).unwrap();
        state.finish(first, request, listing_failed(), now);
        let request = state.begin(other, now, false).unwrap();
        state.finish(other, request, listing_failed(), now);
        assert!(
            state
                .begin(other, now + INITIAL_RETRY_DELAY, false)
                .is_some()
        );
    }

    #[test]
    fn only_the_current_request_can_settle_the_current_checkout() {
        let mut state = State::default();
        let now = Instant::now();
        let first = Path::new("/checkout");
        let other = Path::new("/linked-worktree");
        let old = state.begin(first, now, false).unwrap();
        assert!(state.begin(first, now + MAX_AGE, false).is_none());
        let later = state.begin(other, now, false).unwrap();
        state.finish(other, old.clone(), Ok(listed(["old.txt"])), now);
        assert!(state.begin(other, now, false).is_none());
        assert!(rows(&state, other, "").is_empty());
        state.finish(other, later, Ok(listed(["other.txt"])), now);
        assert_eq!(rows(&state, other, ""), ["other.txt"]);
        assert!(rows(&state, first, "").is_empty());

        state.clear();
        let reopened = state.begin(first, now, false).unwrap();
        state.finish(first, old, listing_failed(), now);
        assert!(state.begin(first, now, false).is_none());
        state.finish(first, reopened, Ok(listed(["new.txt"])), now);
        assert_eq!(rows(&state, first, ""), ["new.txt"]);
    }

    #[test]
    fn returning_to_a_checkout_reuses_the_in_flight_read_and_its_digest_base() {
        let first = Path::new("/device/first");
        let second = Path::new("/device/second");
        let mut state = State::default();
        let now = Instant::now();
        let digest = MentionFilesDigest::of(b"first.rs\0");
        let request = state.begin(first, now, true).unwrap();
        state.finish(
            first,
            request,
            device_result(MentionFilesRead::Listed {
                paths: vec!["first.rs".into()],
                digest,
            }),
            now,
        );

        let now = now + DEVICE_MAX_AGE;
        let first_read = state.begin(first, now, false).unwrap();
        assert_eq!(first_read.1, Some(digest));
        state.hide();
        assert!(state.paths(first).is_none());
        let second_read = state.begin(second, now, true).unwrap();
        assert!(state.begin(first, now, true).is_none());
        assert!(!state.finish(first, second_read, Ok(listed(["second.rs"])), now));
        assert!(state.finish(first, first_read, Ok(ReadResult::Unchanged), now));
        assert_eq!(rows(&state, first, ""), ["first.rs"]);
        assert!(state.paths(second).is_none());
        assert!(!state.is_reading());
    }

    #[test]
    fn a_hidden_chat_reuses_the_pending_file_read_on_return() {
        use chat_ui::tests::{chat_runtime_mut, draft_chat_in};

        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = draft_chat_in(&mut app, Provider::Claude, checkout);
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.set_visible(true).unwrap();
        let target = runtime.target;
        let now = Instant::now();
        let in_flight = runtime.file_suggestions.begin(checkout, now, true).unwrap();
        runtime.set_visible(false).unwrap();
        runtime.set_visible(true).unwrap();
        assert!(
            runtime
                .file_suggestions
                .begin(checkout, now, true)
                .is_none()
        );
        drop(app.handle_chat_ui(Action::Files(target, in_flight, Ok(listed(["visible.rs"])))));
        let runtime = chat_runtime_mut(&mut app, card);
        assert_eq!(
            rows(&runtime.file_suggestions, checkout, ""),
            ["visible.rs"]
        );

        let pending = runtime
            .file_suggestions
            .begin(checkout, Instant::now() + MAX_AGE, false)
            .unwrap();
        runtime.set_visible(false).unwrap();
        drop(app.handle_chat_ui(Action::Files(target, pending, Ok(listed(["hidden.rs"])))));
        let runtime = chat_runtime_mut(&mut app, card);
        assert!(!runtime.file_suggestions.is_reading());
        assert!(runtime.file_suggestions.paths(checkout).is_none());
    }

    #[test]
    fn matches_are_reused_until_query_or_listing_changes() {
        let checkout = Path::new("/checkout");
        let now = Instant::now();
        let mut state = State::default();
        let request = state.begin(checkout, now, false).unwrap();
        state.finish(checkout, request, Ok(listed(["src/main.rs"])), now);
        let before = completion::FILE_MATCHES.with(std::cell::Cell::get);
        for _ in 0..3 {
            assert_eq!(rows(&state, checkout, "sr"), ["src/main.rs"]);
        }
        assert_eq!(
            completion::FILE_MATCHES.with(std::cell::Cell::get),
            before + 1
        );
        assert_eq!(rows(&state, checkout, "src"), ["src/main.rs"]);
        assert_eq!(
            completion::FILE_MATCHES.with(std::cell::Cell::get),
            before + 2
        );

        let now = now + MAX_AGE;
        let request = state.begin(checkout, now, false).unwrap();
        assert_eq!(rows(&state, checkout, "src"), ["src/main.rs"]);
        state.finish(checkout, request, Ok(ReadResult::Unchanged), now);
        assert_eq!(rows(&state, checkout, "src"), ["src/main.rs"]);
        let now = now + MAX_AGE;
        let request = state.begin(checkout, now, false).unwrap();
        state.finish(checkout, request, listing_failed(), now);
        assert_eq!(rows(&state, checkout, "src"), ["src/main.rs"]);
        assert_eq!(
            completion::FILE_MATCHES.with(std::cell::Cell::get),
            before + 2
        );
        assert!(state.begin(checkout, now, false).is_none());
        let now = now + INITIAL_RETRY_DELAY;
        let request = state.begin(checkout, now, false).unwrap();
        state.finish(checkout, request, Ok(listed(["src/lib.rs"])), now);
        assert_eq!(rows(&state, checkout, "src"), ["src/lib.rs"]);
        assert_eq!(
            completion::FILE_MATCHES.with(std::cell::Cell::get),
            before + 3
        );
    }

    #[tokio::test]
    async fn includes_untracked_files_and_deduplicates_index_stages() {
        use std::io::Write;
        use std::process::Stdio;

        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path();
        git(checkout, &["init", "--template="]);
        git(checkout, &["config", "core.excludesFile", "/dev/null"]);
        std::fs::write(checkout.join(".gitignore"), "ignored.txt\n").unwrap();
        for path in ["ignored.txt", "new.txt", "tracked.txt"] {
            std::fs::write(checkout.join(path), "content").unwrap();
        }
        git(checkout, &["add", ".gitignore", "tracked.txt"]);
        let oid = Command::new("git")
            .args(["hash-object", "tracked.txt"])
            .current_dir(checkout)
            .output()
            .unwrap();
        assert!(oid.status.success());
        let oid = std::str::from_utf8(&oid.stdout).unwrap().trim();
        let mut index = Command::new("git")
            .args(["update-index", "--index-info"])
            .current_dir(checkout)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(
            index.stdin.take().unwrap(),
            "100644 {oid} 1\tconflict.txt\n100644 {oid} 2\tconflict.txt"
        )
        .unwrap();
        assert!(index.wait().unwrap().success());

        let request = State::default()
            .begin(checkout, Instant::now(), false)
            .unwrap();
        let ReadResult::Listed(paths, None) = request.read(None).await.unwrap() else {
            panic!("first read lists paths")
        };
        assert_eq!(
            &*paths,
            [".gitignore", "conflict.txt", "new.txt", "tracked.txt"]
        );
        git(checkout, &["add", "new.txt"]);
        assert!(matches!(
            request.read(Some(paths)).await,
            Ok(ReadResult::Unchanged)
        ));
    }

    #[tokio::test]
    async fn a_hung_command_times_out() {
        let mut sleep = super::Command::new("sleep");
        sleep.arg("60");
        let error = read_output(&mut sleep, Duration::from_millis(50))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn refresh_keeps_the_highlighted_path_for_tab_and_enter_until_it_disappears() {
        use chat_ui::test_support::coded_key;
        use chat_ui::tests::{chat_runtime_mut, composer_key_messages, draft_chat_in};
        use iced::keyboard::key::{Code, Named};

        let renderer = crate::app::tests::headless_renderer();
        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path();
        let reordered = ["aaa.txt", "bbb.txt", "ccc.txt", "ddd.txt"];
        let removed = ["aaa.txt", "bbb.txt", "ddd.txt", "eee.txt"];
        for (key, code, new_rows, chosen) in [
            (Named::Tab, Code::Tab, reordered, "ccc.txt"),
            (Named::Enter, Code::Enter, reordered, "ccc.txt"),
            (Named::Tab, Code::Tab, removed, "aaa.txt"),
        ] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = draft_chat_in(&mut app, Provider::Claude, checkout);
            let runtime = chat_runtime_mut(&mut app, card);
            runtime.set_visible(true).unwrap();
            let target = runtime.target;
            runtime.composer_action(text_editor::Action::Edit(text_editor::Edit::Insert('@')));
            let initial = runtime
                .file_suggestions
                .begin(checkout, Instant::now(), false)
                .unwrap();
            drop(app.handle_chat_ui(Action::Files(
                target,
                initial,
                Ok(listed(["bbb.txt", "ccc.txt", "ddd.txt"])),
            )));
            let runtime = chat_runtime_mut(&mut app, card);
            let refresh = runtime
                .file_suggestions
                .begin(checkout, Instant::now() + MAX_AGE, false)
                .unwrap();
            drop(app.handle_chat_ui(Action::CompletionMove(target, true)));
            drop(app.handle_chat_ui(Action::Files(target, refresh, Ok(listed(new_rows)))));

            let messages =
                composer_key_messages(&app, card, 900.0, coded_key(key, code), &renderer);
            let [Message::ChatUi(action @ Action::Complete(_, choice, _))] = messages.as_slice()
            else {
                panic!("key chooses a file")
            };
            assert_eq!(choice.insertion, chosen);
            drop(app.handle_chat_ui(action.clone()));
            assert_eq!(
                chat_runtime_mut(&mut app, card).composer.text(),
                format!("{chosen} ")
            );
        }
    }

    #[test]
    fn refresh_highlights_the_file_typed_in_full_unless_another_was_picked() {
        use chat_ui::tests::{chat_runtime_mut, draft_chat_in};

        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path();
        for (picked, expected) in [(false, "makefile"), (true, "Makefile")] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = draft_chat_in(&mut app, Provider::Claude, checkout);
            let runtime = chat_runtime_mut(&mut app, card);
            runtime.set_visible(true).unwrap();
            let target = runtime.target;
            for character in "@makefile".chars() {
                runtime.composer_action(text_editor::Action::Edit(text_editor::Edit::Insert(
                    character,
                )));
            }
            let initial = runtime
                .file_suggestions
                .begin(checkout, Instant::now(), false)
                .unwrap();
            drop(app.handle_chat_ui(Action::Files(target, initial, Ok(listed(["Makefile"])))));
            if picked {
                drop(app.handle_chat_ui(Action::CompletionMove(target, true)));
            }
            let runtime = chat_runtime_mut(&mut app, card);
            let refresh = runtime
                .file_suggestions
                .begin(checkout, Instant::now() + MAX_AGE, false)
                .unwrap();
            let both = Ok(listed(["Makefile", "makefile"]));
            drop(app.handle_chat_ui(Action::Files(target, refresh, both)));

            let runtime = chat_runtime_mut(&mut app, card);
            let (_, rows) = runtime.completion().unwrap();
            assert_eq!(rows[runtime.completion.highlighted].name, expected);
        }
    }

    async fn file_reply(task: Task<Message>) -> Action {
        let mut stream = iced::runtime::task::into_stream(task).expect("composer schedules a read");
        while let Some(effect) = stream.next().await {
            if let iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(
                action @ Action::Files(..),
            ))) = effect
            {
                return action;
            }
        }
        panic!("composer listing must answer");
    }

    fn type_character(target: Target, character: char) -> Action {
        Action::Composer(
            target,
            text_editor::Action::Edit(text_editor::Edit::Insert(character)),
        )
    }

    #[test]
    fn a_failed_refresh_does_not_show_an_error_for_an_unmatched_mention_with_a_listing() {
        use chat_ui::tests::{chat_runtime_mut, draft_chat_in, visible_text};

        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path();
        let card = draft_chat_in(&mut app, Provider::Claude, checkout);
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.set_visible(true).unwrap();
        let target = runtime.target;
        for character in "@unmatched".chars() {
            drop(app.handle_chat_ui(type_character(target, character)));
        }
        let runtime = chat_runtime_mut(&mut app, card);
        let first = runtime.file_suggestions.pending[0].request.clone();
        drop(app.handle_chat_ui(Action::Files(target, first, Ok(listed(["file.txt"])))));

        let runtime = chat_runtime_mut(&mut app, card);
        let refresh = runtime
            .file_suggestions
            .begin(checkout, Instant::now() + MAX_AGE, false)
            .unwrap();
        drop(app.handle_chat_ui(Action::Files(target, refresh, listing_failed())));
        let runtime = chat_runtime_mut(&mut app, card);
        assert!(rows(&runtime.file_suggestions, checkout, "unmatched").is_empty());
        assert_eq!(
            rows(&runtime.file_suggestions, checkout, "file"),
            ["file.txt"]
        );
        assert!(!visible_text(&app, card).contains(&Failure::ListingFailed.message().to_owned()));
    }

    #[test]
    fn a_new_composer_mention_recovers_after_git_init() {
        use chat_ui::test_support::coded_key;
        use chat_ui::tests::{
            chat_runtime_mut, composer_key_messages, draft_chat_in, visible_text,
        };
        use iced::keyboard::key::{Code, Named};

        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().canonicalize().unwrap();
        git(&parent, &["init", "--template="]);
        let checkout = &parent.join("plain");
        std::fs::create_dir(checkout).unwrap();
        std::fs::write(checkout.join("file.txt"), "untracked").unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = draft_chat_in(&mut app, Provider::Claude, checkout);
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.set_visible(true).unwrap();
        let target = runtime.target;
        drop(app.handle_chat_ui(type_character(target, '@')));
        let request = chat_runtime_mut(&mut app, card).file_suggestions.pending[0]
            .request
            .clone();
        let mut command = request.command();
        command.env("GIT_CEILING_DIRECTORIES", &parent);
        let result = executor.block_on(Request::read_with(&mut command, None));
        assert!(matches!(&result, Err(error) if error.reason == Failure::NotRepository));
        drop(app.handle_chat_ui(Action::Files(target, request, result)));
        let reason = "File suggestions need a Git repository".to_owned();
        assert!(visible_text(&app, card).contains(&reason));

        let renderer = crate::app::tests::headless_renderer();
        for (key, code) in [
            (Named::Tab, Code::Tab),
            (Named::Enter, Code::Enter),
            (Named::ArrowUp, Code::ArrowUp),
            (Named::ArrowDown, Code::ArrowDown),
        ] {
            let messages =
                composer_key_messages(&app, card, 900.0, coded_key(key, code), &renderer);
            assert!(!messages.iter().any(|message| matches!(
                message,
                Message::ChatUi(Action::Complete(..) | Action::CompletionMove(..))
            )));
        }

        drop(app.handle_chat_ui(type_character(target, 'f')));
        assert!(
            chat_runtime_mut(&mut app, card)
                .file_suggestions
                .pending
                .is_empty()
        );
        let messages = composer_key_messages(
            &app,
            card,
            900.0,
            coded_key(Named::Escape, Code::Escape),
            &crate::app::tests::headless_renderer(),
        );
        let [Message::ChatUi(action @ Action::CompletionDismiss(_))] = messages.as_slice() else {
            panic!("Escape dismisses the file suggestion message");
        };
        drop(app.handle_chat_ui(action.clone()));
        assert!(!visible_text(&app, card).contains(&reason));

        git(checkout, &["init"]);
        drop(app.handle_chat_ui(type_character(target, ' ')));
        let retry = app.handle_chat_ui(type_character(target, '@'));
        assert!(
            chat_runtime_mut(&mut app, card)
                .file_suggestions
                .is_reading()
        );
        assert!(!visible_text(&app, card).contains(&reason));
        let recovered = executor.block_on(file_reply(retry));
        drop(app.handle_chat_ui(recovered));
        let text = visible_text(&app, card);
        assert!(text.contains(&"file.txt".to_owned()));
        assert!(!text.contains(&reason));
    }

    #[tokio::test]
    async fn composer_refreshes_after_staged_add_rename_and_removal() {
        use chat_ui::tests::{chat_runtime_mut, draft_chat_in};

        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path();
        git(checkout, &["init"]);
        std::fs::write(checkout.join("file-before.txt"), "rename me").unwrap();
        std::fs::write(checkout.join("file-remove.txt"), "delete me").unwrap();
        git(checkout, &["add", "."]);

        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = draft_chat_in(&mut app, Provider::Claude, checkout);
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.set_visible(true).unwrap();
        let target = runtime.target;
        let first = file_reply(app.handle_chat_ui(type_character(target, '@'))).await;
        drop(app.handle_chat_ui(first));
        let runtime = chat_runtime_mut(&mut app, card);
        assert_eq!(
            rows(&runtime.file_suggestions, checkout, ""),
            ["file-before.txt", "file-remove.txt"]
        );

        git(checkout, &["mv", "file-before.txt", "file-after.txt"]);
        git(checkout, &["rm", "-f", "file-remove.txt"]);
        std::fs::write(checkout.join("file-added.txt"), "new").unwrap();
        git(checkout, &["add", "file-added.txt"]);
        let finished = runtime.file_suggestions.finished.as_mut().unwrap();
        finished.refresh_at = Instant::now();

        let refreshed = file_reply(app.handle_chat_ui(type_character(target, 'f'))).await;
        drop(app.handle_chat_ui(refreshed));
        let runtime = chat_runtime_mut(&mut app, card);
        let (_, candidates) = runtime.completion().unwrap();
        assert_eq!(
            candidates
                .into_iter()
                .map(|row| row.name)
                .collect::<Vec<_>>(),
            ["file-added.txt", "file-after.txt"]
        );
    }
}
