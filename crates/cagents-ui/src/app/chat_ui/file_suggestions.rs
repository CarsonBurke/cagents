use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::process::Command;

use super::completion;

/// Recheck on composer input so even checkouts without file watches stay
/// current, while a burst of typing shares one listing.
const MAX_AGE: Duration = Duration::from_secs(2);
/// A device's listing comes over its connection with the rest of a
/// source-control snapshot, so a device window rechecks less often.
const DEVICE_MAX_AGE: Duration = Duration::from_secs(15);
const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(250);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// A device's read crosses its connection, which may be slow to answer.
const DEVICE_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// The allocation identifies one read, even across leaving and returning to
/// the same checkout while its old read is still running.
#[derive(Debug, Clone)]
pub struct Request(Arc<PathBuf>);

#[derive(Clone)]
pub enum ReadResult {
    Unchanged,
    Listed(Arc<[String]>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    NotRepository,
    TimedOut,
    GitUnavailable,
    CheckoutUnavailable,
    ListingFailed,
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
            Self::GitUnavailable => "Could not start Git to list files",
            Self::CheckoutUnavailable => "Git could not open the working folder",
            Self::ListingFailed => "Git could not list files in the working folder",
        }
    }
}

impl Request {
    fn command(&self) -> Command {
        let mut git = Command::new("git");
        // Git enters the checkout after exec, so a stalled mount is covered
        // by the read deadline as well as a stall during the listing itself.
        git.env("LC_ALL", "C").arg("-C").arg(&*self.0).args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ]);
        git
    }

    pub(super) async fn read(
        &self,
        previous: Option<Arc<[String]>>,
    ) -> Result<ReadResult, ReadError> {
        if crate::device::is_remote() {
            return self.read_device(previous).await;
        }
        Self::read_with(&mut self.command(), previous).await
    }

    /// A device window's conversation works in a checkout on the device, so
    /// the device's Git lists it: the same listing, from the source-control
    /// snapshot the device's Files and Changes read.
    async fn read_device(&self, previous: Option<Arc<[String]>>) -> Result<ReadResult, ReadError> {
        use crate::repository::{RepositoryRequest, SnapshotOptions, SnapshotRead};
        let worktree = (*self.0).clone();
        let cancellation = crate::process::CancellationToken::default();
        let reader = cancellation.clone();
        let read = tokio::task::spawn_blocking(move || {
            cagents_source_control::answer_repository(
                RepositoryRequest::Snapshot {
                    worktree,
                    options: SnapshotOptions {
                        untracked_changes: false,
                        untracked_files: true,
                    },
                    previous: None,
                    files: true,
                },
                &reader,
            )?
            .into_snapshot()
        });
        let snapshot = match tokio::time::timeout(DEVICE_READ_TIMEOUT, read).await {
            Err(_) => {
                cancellation.cancel();
                return Err(ReadError {
                    reason: Failure::TimedOut,
                    detail: "the device's file listing timed out".into(),
                });
            }
            Ok(Err(error)) => {
                return Err(ReadError {
                    reason: Failure::ListingFailed,
                    detail: error.to_string(),
                });
            }
            Ok(Ok(Err(error))) => {
                return Err(ReadError {
                    reason: if error.contains("not a git repository") {
                        Failure::NotRepository
                    } else if error.starts_with("The device checkout could not be found") {
                        Failure::CheckoutUnavailable
                    } else {
                        Failure::ListingFailed
                    },
                    detail: error,
                });
            }
            Ok(Ok(Ok(SnapshotRead::Unchanged))) => return Ok(ReadResult::Unchanged),
            Ok(Ok(Ok(SnapshotRead::Changed { snapshot, .. }))) => snapshot,
        };
        let mut paths: Vec<String> = snapshot
            .files
            .paths
            .iter()
            .filter_map(|path| path.as_os_str().to_str().map(str::to_owned))
            .collect();
        paths.sort_unstable();
        paths.dedup();
        Ok(if previous.as_deref() == Some(paths.as_slice()) {
            ReadResult::Unchanged
        } else {
            ReadResult::Listed(paths.into())
        })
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
            // Git also uses exit 128 for errors such as unsafe ownership,
            // broken worktree metadata, and failure to enter the directory.
            // Warnings, such as one about the configuration, can precede
            // the fatal line.
            let fatal = stderr.lines().find(|line| line.starts_with("fatal: "));
            let reason = match fatal.unwrap_or_default() {
                line if output.status.code() == Some(128)
                    && (line
                        == "fatal: not a git repository (or any of the parent directories): .git"
                        || line.starts_with(
                            "fatal: not a git repository (or any parent up to mount point ",
                        )) =>
                {
                    Failure::NotRepository
                }
                line if line.starts_with("fatal: cannot change to ") => {
                    Failure::CheckoutUnavailable
                }
                _ => Failure::ListingFailed,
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
        // Git can list a tracked path once per index stage. Canonical order
        // also lets a file move from untracked to tracked without replacing
        // an otherwise identical listing and its match cache.
        tokio::task::spawn_blocking(move || {
            let mut paths: Vec<_> = output
                .stdout
                .split(|byte| *byte == 0)
                .filter(|path| !path.is_empty())
                .filter_map(|path| std::str::from_utf8(path).ok().map(str::to_owned))
                .collect();
            paths.sort_unstable();
            paths.dedup();
            if previous.as_deref() == Some(paths.as_slice()) {
                ReadResult::Unchanged
            } else {
                ReadResult::Listed(paths.into())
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
    failure: Option<Failure>,
}

#[derive(Default)]
pub(super) struct State {
    finished: Option<Finished>,
    pending: Option<Request>,
}

impl State {
    pub(super) fn clear(&mut self) {
        self.finished = None;
        self.pending = None;
    }

    #[cfg(test)]
    pub(super) fn is_reading(&self) -> bool {
        self.pending.is_some()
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
            .as_ref()
            .is_some_and(|read| *read.0 == checkout)
        {
            return None;
        }
        if let Some(finished) = &mut self.finished {
            // Reopening a failed mention is a chance to discover `git init`.
            // More letters in the same mention cannot restart that probe. A
            // listing that timed out keeps its backoff: each new mention
            // would otherwise restart a scan that already took the deadline.
            if opened
                && finished
                    .failure
                    .is_some_and(|failure| failure != Failure::TimedOut)
            {
                finished.next_retry_delay = INITIAL_RETRY_DELAY;
            } else if finished.failure == Some(Failure::NotRepository) || now < finished.refresh_at
            {
                return None;
            }
        }
        let request = Request(Arc::new(checkout.to_owned()));
        self.pending = Some(request.clone());
        Some(request)
    }

    pub(super) fn finish(
        &mut self,
        checkout: &Path,
        request: Request,
        result: Result<ReadResult, ReadError>,
        now: Instant,
    ) -> bool {
        if !self
            .pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(&pending.0, &request.0))
        {
            return false;
        }
        self.pending = None;
        if *request.0 != checkout {
            return false;
        }
        let finished = self.finished.get_or_insert(Finished {
            checkout: request.0,
            refresh_at: now,
            next_retry_delay: INITIAL_RETRY_DELAY,
            listing: None,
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
        } else {
            let delay = finished.next_retry_delay;
            finished.next_retry_delay = (delay * 2).min(MAX_RETRY_DELAY);
            delay
        };
        finished.refresh_at = now + delay;
        match result {
            Ok(ReadResult::Listed(paths)) => {
                finished.listing = Some(Listing {
                    paths,
                    matches: RefCell::default(),
                });
                true
            }
            Ok(ReadResult::Unchanged) => false,
            Err(error) => {
                if error.reason == Failure::NotRepository {
                    finished.listing = None;
                }
                tracing::debug!(?checkout, error = %error.detail, "Could not list files for composer suggestions");
                false
            }
        }
    }

    fn finished(&self, checkout: &Path) -> Option<&Finished> {
        self.finished
            .as_ref()
            .filter(|finished| *finished.checkout == checkout)
    }

    pub(super) fn failure_message(&self, checkout: &Path) -> Option<&'static str> {
        self.finished(checkout)?.failure.map(Failure::message)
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

    fn rows<'a>(state: &'a State, checkout: &Path, query: &str) -> Vec<&'a str> {
        state
            .candidates(checkout, query)
            .into_iter()
            .map(|row| row.name)
            .collect()
    }

    fn listed<const N: usize>(paths: [&str; N]) -> ReadResult {
        ReadResult::Listed(Arc::new(paths.map(str::to_owned)))
    }

    fn listing_failed() -> Result<ReadResult, ReadError> {
        Err(ReadError {
            reason: Failure::ListingFailed,
            detail: "listing failed".into(),
        })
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
            state.failure_message(checkout),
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
        let result = request.read(None).await;
        assert!(matches!(&result, Ok(ReadResult::Listed(paths)) if paths.is_empty()));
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
            state.failure_message(checkout),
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
        let mut state = State::default();
        let now = Instant::now();
        let request = state.begin(checkout, now, true).unwrap();
        let timed_out = Err(ReadError {
            reason: Failure::TimedOut,
            detail: "timed out".into(),
        });
        state.finish(checkout, request, timed_out, now);
        assert!(state.begin(checkout, now, true).is_none());
        assert!(
            state
                .begin(checkout, now + INITIAL_RETRY_DELAY, true)
                .is_some()
        );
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
        let ReadResult::Listed(paths) = request.read(None).await.unwrap() else {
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
        let checkout = directory.path();
        std::fs::write(checkout.join("file.txt"), "untracked").unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = draft_chat_in(&mut app, Provider::Claude, checkout);
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.set_visible(true).unwrap();
        let target = runtime.target;
        let first = executor
            .block_on(async { file_reply(app.handle_chat_ui(type_character(target, '@'))).await });
        drop(app.handle_chat_ui(first));
        let reason = "File suggestions need a Git repository".to_owned();
        assert!(visible_text(&app, card).contains(&reason));

        drop(app.handle_chat_ui(type_character(target, 'f')));
        assert!(
            chat_runtime_mut(&mut app, card)
                .file_suggestions
                .pending
                .is_none()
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
        let recovered = executor
            .block_on(async { file_reply(app.handle_chat_ui(type_character(target, '@'))).await });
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
