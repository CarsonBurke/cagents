//! Keeps the open review on this computer, one save at a time. What changes
//! while one is being written waits, and the newest of it goes out next.

use super::*;
use cosmic::iced::futures::{StreamExt, channel::mpsc, stream};
use std::sync::{Mutex, PoisonError, Weak};

/// The review as it was when it, or what is written on it, changed.
pub(super) struct Save {
    pub(super) store: Arc<dyn cache::Store>,
    /// Everything but the drafts, which typing leaves as it is.
    pub(super) review: Arc<cache::Snapshot>,
    pub(super) drafts: Option<cache::Drafts>,
    /// The version `drafts` are saved as, if they changed.
    pub(super) drafts_version: Option<String>,
    pub(super) drafts_basis: Option<String>,
    pub(super) saved_ms: u64,
    pub(super) generation: u64,
    pub(super) order: u64,
    /// Taken when this was handed over rather than when it is written, so that
    /// another window's later draft stays.
    pub(super) write_order: Result<cache::WriteOrder, String>,
}

impl Save {
    fn write(self) -> Action {
        let Self {
            store,
            review,
            drafts,
            drafts_version,
            drafts_basis,
            saved_ms,
            generation,
            order,
            write_order,
        } = self;
        let save = move |version: Option<String>| {
            let mut review = Arc::unwrap_or_clone(review);
            review.drafts = drafts;
            review.drafts_changed = version.is_some();
            review.drafts_version = version;
            review.drafts_basis = drafts_basis;
            review.saved_ms = saved_ms;
            store.save(&review, &write_order?)
        };
        let version = drafts_version.clone();
        // One that panics must not take the one waiting along.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || save(version)))
            .unwrap_or_else(|_| Err("Saving it failed unexpectedly.".into()));
        Action::CacheSaved {
            generation,
            order,
            draft_version: drafts_version,
            result,
        }
    }
}

#[derive(Default)]
struct Queue {
    waiting: Option<Save>,
    /// Nothing takes what waits any more.
    ended: bool,
}

/// What is saved after the save being written. The thread that writes owns it,
/// so that what waits is saved even if the review is closed meanwhile.
struct Lane(Mutex<Queue>);

impl Lane {
    fn queue(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn next(&self) -> Option<Save> {
        let mut queue = self.queue();
        let next = queue.waiting.take();
        queue.ended = next.is_none();
        next
    }

    /// Has `save` written next, or returns it when this has ended.
    fn hand(&self, save: Save) -> Option<Save> {
        let mut queue = self.queue();
        if queue.ended {
            return Some(save);
        }
        queue.waiting = Some(save);
        None
    }
}

/// The saves of the open review.
#[derive(Default)]
pub(super) struct Saves(Weak<Lane>);

impl Saves {
    /// Takes back the save that waits, so that a newer one can replace it. It
    /// never reaches the disk and has no answer.
    pub(super) fn withdraw(&self) -> Option<Save> {
        self.0.upgrade()?.queue().waiting.take()
    }

    /// Writes `save` as soon as none is being written. The task answers with
    /// an [`Action::CacheSaved`] for each one written until none waits.
    pub(super) fn push(&mut self, save: Save) -> ActionTask {
        let save = match self.0.upgrade() {
            Some(lane) => match lane.hand(save) {
                Some(save) => save,
                None => return ActionTask::none(),
            },
            None => save,
        };
        let lane = Arc::new(Lane(Mutex::new(Queue {
            waiting: Some(save),
            ended: false,
        })));
        self.0 = Arc::downgrade(&lane);
        let written = stream::once(async move {
            let (answers, answered) = mpsc::unbounded();
            drop(tokio::task::spawn_blocking(move || {
                while let Some(save) = lane.next() {
                    // Nobody listens once the review is closed.
                    let _ = answers.unbounded_send(save.write());
                }
            }));
            answered
        })
        .flatten();
        ActionTask::run(written, |action| action)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pull_request_review::discussion_ui::{self, test_support::ready_unselected};
    use cosmic::widget::text_editor;
    use std::sync::mpsc as channel;

    /// Says that a save began, and writes it once it may.
    struct Gated {
        store: cache::JsonStore,
        begun: mpsc::UnboundedSender<cache::Snapshot>,
        gate: Mutex<channel::Receiver<()>>,
        fails: bool,
    }

    impl cache::Store for Gated {
        fn load(&self, key: &PullRequestKey) -> Result<Option<cache::Snapshot>, String> {
            self.store.load(key)
        }

        fn save(
            &self,
            snapshot: &cache::Snapshot,
            order: &cache::WriteOrder,
        ) -> Result<bool, String> {
            let _ = self.begun.unbounded_send(snapshot.clone());
            // Lets everything through once the test drops the other end.
            let _ = self
                .gate
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10));
            if self.fails {
                return Err("The disk is full".into());
            }
            self.store.save(snapshot, order)
        }
    }

    struct Test {
        directory: tempfile::TempDir,
        state: State,
        key: PullRequestKey,
        begun: mpsc::UnboundedReceiver<cache::Snapshot>,
        open: channel::Sender<()>,
    }

    fn opened(fails: bool) -> Test {
        let directory = tempfile::tempdir().unwrap();
        let (begin, begun) = mpsc::unbounded();
        let (open, gate) = channel::channel();
        let mut state = ready_unselected();
        state.cache = Some(Arc::new(Gated {
            store: cache::JsonStore::new(directory.path().join("cache")),
            begun: begin,
            gate: Mutex::new(gate),
            fails,
        }));
        let key = state.snapshot().unwrap().key;
        Test {
            directory,
            state,
            key,
            begun,
            open,
        }
    }

    /// Types `text` in the comment box, and what saves it.
    fn typed(state: &mut State, text: &str) -> ActionTask {
        let edit = text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(text.to_owned())));
        drop(state.update_discussion(discussion_ui::Action::CommentBox(edit)));
        state.persist_cache()
    }

    fn comment(saved: &cache::Snapshot) -> &str {
        (saved.drafts.as_ref()).map_or("", |drafts| drafts.comment.trim_end())
    }

    fn starts_nothing(task: ActionTask) -> bool {
        iced::runtime::task::into_stream(task).is_none()
    }

    async fn answers(task: ActionTask) -> Vec<Action> {
        let mut stream = iced::runtime::task::into_stream(task).expect("a save");
        let mut answers = Vec::new();
        while let Some(answer) = stream.next().await {
            if let iced::runtime::Action::Output(answer) = answer {
                answers.push(answer);
            }
        }
        answers
    }

    #[tokio::test]
    async fn what_is_typed_during_a_save_goes_out_once_after_it() {
        let mut it = opened(false);
        let first = tokio::spawn(answers(typed(&mut it.state, "a")));
        assert_eq!(comment(&it.begun.next().await.unwrap()), "a");
        let review = it.state.saved_review.clone().unwrap();
        for text in ["b", "c", "d"] {
            assert!(starts_nothing(typed(&mut it.state, text)));
            let kept = it.state.saved_review.as_ref().unwrap();
            assert!(Arc::ptr_eq(&review, kept), "the files aren't listed again");
        }

        drop(it.open);
        let answers = first.await.unwrap();
        assert_eq!(answers.len(), 2);
        for answer in answers {
            assert!(it.state.waits_for_draft(), "the newest isn't saved yet");
            drop(it.state.update_inner(answer));
        }
        assert!(!it.state.waits_for_draft());
        assert_eq!(comment(&it.begun.next().await.unwrap()), "abcd");
        assert!(it.begun.try_recv().is_err(), "nothing else was saved");

        it.state.cache_dirty = true;
        drop(it.state.persist_cache());
        assert!(!Arc::ptr_eq(
            &review,
            it.state.saved_review.as_ref().unwrap()
        ));
    }

    #[tokio::test]
    async fn the_newest_text_is_saved_though_its_review_is_gone() {
        for closed in [true, false] {
            let mut it = opened(false);
            let first = tokio::spawn(answers(typed(&mut it.state, "a")));
            it.begun.next().await.unwrap();
            assert!(starts_nothing(typed(&mut it.state, "b")));
            if closed {
                drop(it.state);
                // Nor does anything listen for the answers.
                first.abort();
                assert!(first.await.unwrap_err().is_cancelled());
                drop(it.open);
            } else {
                it.state.reset_target();
                drop(it.open);
                assert_eq!(first.await.unwrap().len(), 2);
            }
            assert_eq!(comment(&it.begun.next().await.unwrap()), "ab");
            if closed {
                // The store goes with the last save, once that is written.
                assert!(it.begun.next().await.is_none());
            }
            let store = cache::JsonStore::new(it.directory.path().join("cache"));
            let saved = cache::Store::load(&store, &it.key).unwrap().unwrap();
            assert_eq!(comment(&saved), "ab", "{closed}");
        }
    }

    #[tokio::test]
    async fn a_save_that_fails_waits_for_the_next_change() {
        let mut it = opened(true);
        drop(it.open);
        for (text, all) in [("a", "a"), ("b", "ab")] {
            let answered = answers(typed(&mut it.state, text)).await;
            assert_eq!(answered.len(), 1);
            for answer in answered {
                drop(it.state.update_inner(answer));
            }
            assert!(it.state.cache_save_error.is_some());
            assert!(starts_nothing(it.state.persist_cache()));
            assert_eq!(comment(&it.begun.next().await.unwrap()), all);
            assert!(it.begun.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn a_save_that_never_ran_holds_back_no_other() {
        let mut it = opened(false);
        drop(it.open);
        drop(typed(&mut it.state, "a"));
        assert_eq!(answers(typed(&mut it.state, "b")).await.len(), 1);
        assert_eq!(comment(&it.begun.next().await.unwrap()), "ab");
    }

    /// What waited here is older than what another window saved meanwhile.
    #[tokio::test]
    async fn a_save_that_waited_leaves_another_windows_newer_draft() {
        let mut it = opened(false);
        let first = tokio::spawn(answers(typed(&mut it.state, "a")));
        it.begun.next().await.unwrap();
        assert!(starts_nothing(typed(&mut it.state, "b")));

        let store = Arc::new(cache::JsonStore::new(it.directory.path().join("cache")));
        let mut other = ready_unselected();
        other.cache = Some(store.clone());
        for answer in answers(typed(&mut other, "theirs")).await {
            drop(other.update_inner(answer));
        }
        assert!(!other.waits_for_draft());

        drop(it.open);
        for answer in first.await.unwrap() {
            drop(it.state.update_inner(answer));
        }
        assert!(it.state.waits_for_draft(), "the text here isn't saved");
        let saved = cache::Store::load(&*store, &it.key).unwrap().unwrap();
        assert_eq!(comment(&saved), "theirs");
    }
}
