use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::completion;

/// Recheck on composer input so even checkouts without file watches stay
/// current, while a burst of typing shares one listing.
const MAX_AGE: Duration = Duration::from_secs(2);
const RETRY_AFTER: Duration = Duration::from_millis(250);

/// The allocation identifies one read, even across leaving and returning to
/// the same checkout while its old read is still running.
#[derive(Debug, Clone)]
pub struct Request(Arc<Read>);

#[derive(Debug)]
struct Read {
    checkout: PathBuf,
    started: Instant,
}

impl Request {
    pub(super) fn read(&self) -> io::Result<Arc<[String]>> {
        let output = std::process::Command::new("git")
            .args(["ls-files", "-z", "--cached"])
            .current_dir(&self.0.checkout)
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "git ls-files exited with {}",
                output.status
            )));
        }
        Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .filter_map(|path| std::str::from_utf8(path).ok().map(str::to_owned))
            .collect())
    }
}

struct Listing {
    paths: Arc<[String]>,
    matches: RefCell<Option<(String, Vec<usize>)>>,
}

struct Finished {
    read: Arc<Read>,
    listing: Option<Listing>,
}

#[derive(Default)]
pub(super) struct State {
    finished: Option<Finished>,
    pending: Option<Request>,
    device_notice_shown: bool,
}

impl State {
    pub(super) fn clear(&mut self) {
        self.finished = None;
        self.pending = None;
    }

    pub(super) fn show_device_notice(&mut self) -> bool {
        !std::mem::replace(&mut self.device_notice_shown, true)
    }

    pub(super) fn begin(&mut self, checkout: &Path, now: Instant) -> Option<Request> {
        if self
            .finished
            .as_ref()
            .is_some_and(|finished| finished.read.checkout != checkout)
        {
            self.finished = None;
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|read| read.0.checkout == checkout)
            || self.finished.as_ref().is_some_and(|finished| {
                let age = now.duration_since(finished.read.started);
                age < if finished.listing.is_some() {
                    MAX_AGE
                } else {
                    RETRY_AFTER
                }
            })
        {
            return None;
        }
        let request = Request(Arc::new(Read {
            checkout: checkout.to_owned(),
            started: now,
        }));
        self.pending = Some(request.clone());
        Some(request)
    }

    pub(super) fn finish(
        &mut self,
        checkout: &Path,
        request: Request,
        result: Result<Arc<[String]>, String>,
    ) {
        if !self
            .pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(&pending.0, &request.0))
        {
            return;
        }
        self.pending = None;
        if request.0.checkout != checkout {
            return;
        }
        let listing = match result {
            Ok(paths) => Some(Listing {
                paths,
                matches: RefCell::default(),
            }),
            Err(error) => {
                tracing::debug!(?checkout, %error, "Could not list files for composer suggestions");
                None
            }
        };
        self.finished = Some(Finished {
            read: request.0,
            listing,
        });
    }

    pub(super) fn candidates(
        &self,
        checkout: &Path,
        query: &str,
    ) -> Vec<completion::Candidate<'_>> {
        let Some(listing) = self
            .finished
            .as_ref()
            .filter(|finished| finished.read.checkout == checkout)
            .and_then(|finished| finished.listing.as_ref())
        else {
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

    #[test]
    fn failed_read_retries_sooner_than_a_successful_empty_listing() {
        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path();
        let now = Instant::now();
        let mut state = State::default();
        let failed = state.begin(checkout, now).unwrap();
        let error = failed.read().unwrap_err();
        state.finish(checkout, failed, Err(error.to_string()));
        assert!(state.begin(checkout, now).is_none());

        git(checkout, &["init"]);
        let retry = now + RETRY_AFTER;
        let request = state
            .begin(checkout, retry)
            .expect("the failed read can retry");
        let empty = request.read().unwrap();
        assert!(empty.is_empty());
        state.finish(checkout, request, Ok(empty));
        assert!(state.begin(checkout, retry + RETRY_AFTER).is_none());
        assert!(state.begin(checkout, retry + MAX_AGE).is_some());
    }

    #[test]
    fn only_the_current_request_can_settle_the_current_checkout() {
        let mut state = State::default();
        let now = Instant::now();
        let first = Path::new("/checkout");
        let other = Path::new("/linked-worktree");
        let old = state.begin(first, now).unwrap();
        assert!(state.begin(first, now + MAX_AGE).is_none());
        let later = state.begin(other, now).unwrap();
        state.finish(other, old.clone(), Ok(Arc::new(["old.txt".into()])));
        assert!(state.begin(other, now).is_none());
        assert!(rows(&state, other, "").is_empty());
        state.finish(other, later, Ok(Arc::new(["other.txt".into()])));
        assert_eq!(rows(&state, other, ""), ["other.txt"]);
        assert!(rows(&state, first, "").is_empty());

        state.clear();
        let reopened = state.begin(first, now).unwrap();
        state.finish(first, old, Err("late failure".into()));
        assert!(state.begin(first, now).is_none());
        state.finish(first, reopened, Ok(Arc::new(["new.txt".into()])));
        assert_eq!(rows(&state, first, ""), ["new.txt"]);
    }

    #[test]
    fn matches_are_reused_until_query_or_listing_changes() {
        let checkout = Path::new("/checkout");
        let now = Instant::now();
        let mut state = State::default();
        let request = state.begin(checkout, now).unwrap();
        state.finish(checkout, request, Ok(Arc::new(["src/main.rs".into()])));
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

        let request = state.begin(checkout, now + MAX_AGE).unwrap();
        assert_eq!(rows(&state, checkout, "src"), ["src/main.rs"]);
        state.finish(checkout, request, Ok(Arc::new(["src/lib.rs".into()])));
        assert_eq!(rows(&state, checkout, "src"), ["src/lib.rs"]);
        assert_eq!(
            completion::FILE_MATCHES.with(std::cell::Cell::get),
            before + 3
        );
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
        Arc::get_mut(&mut finished.read).unwrap().started = Instant::now() - MAX_AGE;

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
