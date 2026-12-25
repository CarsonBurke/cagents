//! Letting go of a window for another program, and taking it back if that one
//! fails.

use std::{
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use cagents::window_words::{Facts, Speaker, Word};
use cagents_window_store::{
    CarriedBarrier, CarriedFiles, LentCarried, LentCarriedFiles, StateStore, StoreError,
};

use super::super::{
    Opening,
    window_state::{SettingsSaved, WorkspaceSave},
};
use crate::take_over::Hold;

/// For all the saves, from `let_go` on. The host gives a little longer, and
/// then ends a window that hasn't let go.
pub(super) const SAVED: Duration = Duration::from_millis(1500);
/// Longer than any host waits for the next program's first picture.
const ANSWERED: Duration = Duration::from_secs(20);

/// What the host answers once the window is let go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Answer {
    End,
    Stay,
}

/// What is left to do for the program that leaves.
pub(super) struct Leaving {
    /// When everything has to be saved.
    pub(super) until: Instant,
    pub(super) save: WorkspaceSave,
    /// Whether the person changed a setting that isn't on disk. Otherwise a
    /// settings file that can't be written is no reason to stay.
    pub(super) settings_matter: bool,
    pub(super) store: Arc<StateStore>,
    /// What is kept beside the store.
    pub(super) carried: Option<CarriedBarrier>,
    /// Files named by what is kept beside the store.
    pub(super) carried_files: Option<CarriedFiles>,
    pub(super) hold: Arc<Hold>,
    pub(super) opening: Option<Opening>,
    pub(super) host: Speaker,
    pub(super) facts: Facts,
    pub(super) answer: mpsc::Receiver<Answer>,
}

/// How it went.
#[derive(Clone, Debug)]
pub struct Left {
    pub(super) settings: Result<SettingsSaved, String>,
    pub(super) how: How,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum How {
    /// The next program shows the window.
    Replaced,
    /// The window is this program's as before.
    Kept,
    /// This program put the change off itself because a save failed or took
    /// too long, rather than the next program failing.
    PutOff,
    /// It is nobody's, and this program can't go on with what is on disk.
    Lost {
        /// Whether its version can: another one may have raised the schema.
        readable: bool,
    },
    /// Meanwhile somebody opened the window, and has it.
    Taken,
}

impl Leaving {
    pub(super) fn run(self) -> Left {
        let left = || self.until.saturating_duration_since(Instant::now());
        let (settings, saved) = self.save.run(left());
        let mut lent_carried = None;
        let mut lent_files = None;
        let unsaved = match (&settings, saved) {
            (_, Err(error)) => Some(error),
            (Err(error), Ok(())) if self.settings_matter => Some(error.clone()),
            _ => {
                if let Some(carried) = &self.carried {
                    lent_carried = carried.lend(left());
                }
                if self.carried.is_some() && lent_carried.is_none() {
                    Some("its latest changes aren't on disk".into())
                } else {
                    if let Some(files) = &self.carried_files {
                        lent_files = files.lend(left());
                    }
                    if self.carried_files.is_some() && lent_files.is_none() {
                        Some("its carried files are still being cleaned up".into())
                    } else if left().is_zero() {
                        Some("its saves took too long".into())
                    } else {
                        None
                    }
                }
            }
        };
        let resume_carried = |carried: Option<LentCarried>, files: Option<LentCarriedFiles>| {
            if let Some(carried) = carried {
                carried.resume();
            }
            if let Some(files) = files {
                files.take_back();
            }
        };
        let end = |how| Left { settings, how };
        if let Some(error) = unsaved {
            resume_carried(lent_carried, lent_files);
            tracing::warn!(%error, "this window keeps its program, as it couldn't save");
            if self.answer.try_recv().is_ok() {
                return end(How::Kept);
            }
            let _ = self.host.say(Word::Withdraw);
            return end(How::PutOff);
        }
        // The next program failed before anything was let go.
        if self.answer.try_recv().is_ok() {
            resume_carried(lent_carried, lent_files);
            return end(How::Kept);
        }
        let lent = match self.store.lend() {
            Ok(lent) => lent,
            Err(error) => {
                resume_carried(lent_carried, lent_files);
                tracing::warn!(%error, "this window keeps its program, as its data stays open");
                if self.answer.try_recv().is_ok() {
                    return end(How::Kept);
                }
                let _ = self.host.say(Word::Withdraw);
                return end(How::PutOff);
            }
        };
        if let Some(opening) = self.opening {
            opening.over();
        }
        self.hold.let_go();
        // Without a host the answer never comes, as nobody can take over.
        let answer = match self.host.say(Word::Gone(self.facts)) {
            Ok(()) => self.answer.recv_timeout(ANSWERED).unwrap_or(Answer::Stay),
            Err(_) => Answer::Stay,
        };
        if answer == Answer::End {
            return end(How::Replaced);
        }
        // The lease first: whoever has it may write to the database.
        if let Err(error) = self.hold.take_back() {
            tracing::error!(%error, "this window could not be taken back");
            return end(if cagents::instance::is_already_running(&error) {
                How::Taken
            } else {
                How::Lost { readable: true }
            });
        }
        match lent.take_back() {
            Ok(true) => {
                if let Some(carried) = lent_carried {
                    carried.take_back();
                }
                if let Some(files) = lent_files {
                    files.take_back();
                }
                end(How::Kept)
            }
            Ok(false) => {
                self.hold.let_go();
                end(How::Lost { readable: true })
            }
            Err(error) => {
                tracing::error!(%error, "this window's data could not be opened again");
                self.hold.let_go();
                end(How::Lost {
                    readable: !matches!(error, StoreError::UnsupportedSchema { .. }),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        path::Path,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        thread::JoinHandle,
    };

    use cagents::{
        instance::ApplicationLeaseError,
        model::{BootId, WorkspaceId, WorkspaceState},
        window_words::{self, Heard, Listener},
    };
    use cagents_window_store::{Carried, CarriedKey, CarriedState, SnapshotBase};

    use super::*;

    /// A window that leaves, seen from its host.
    struct Window {
        directory: tempfile::TempDir,
        store: Arc<StateStore>,
        /// The program's own, which outlives the leaving.
        _hold: Arc<Hold>,
        /// How many programs hold the lease.
        held: Arc<AtomicUsize>,
        /// Whether somebody has opened the window meanwhile.
        opened: Arc<AtomicBool>,
        saves: mpsc::Sender<Result<(), String>>,
        answers: mpsc::Sender<Answer>,
        hears: Listener,
        leaves: JoinHandle<Left>,
    }

    struct Lease(Arc<AtomicUsize>);

    impl Drop for Lease {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn open(directory: &Path) -> StateStore {
        StateStore::open(directory.join("sessions.sqlite3"), BootId::new("boot")).unwrap()
    }

    impl Window {
        fn leaves(settings_matter: bool) -> Self {
            let soon = Instant::now() + cagents::test_timing::EVENTUALLY;
            Self::leaves_until(soon, settings_matter)
        }

        fn leaves_until(until: Instant, settings_matter: bool) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let store = Arc::new(open(directory.path()));
            let (held, opened) = (Arc::<AtomicUsize>::default(), Arc::<AtomicBool>::default());
            let hold = Arc::new(Hold::taken_with({
                let (held, opened) = (Arc::clone(&held), Arc::clone(&opened));
                move || {
                    if opened.load(Ordering::SeqCst) {
                        return Err(std::io::Error::other(ApplicationLeaseError::AlreadyRunning));
                    }
                    assert_eq!(held.fetch_add(1, Ordering::SeqCst), 0);
                    Ok(Box::new(Lease(Arc::clone(&held))))
                }
            }));
            let (mine, host) = window_words::pair().unwrap();
            let (speaker, _) = window_words::on(mine).unwrap();
            let (_, hears) = window_words::on(host).unwrap();
            let (saves, flush) = mpsc::channel();
            let (answers, answer) = mpsc::channel();
            let leaving = Leaving {
                until,
                save: WorkspaceSave {
                    edits: Vec::new(),
                    settings: Err("settings.toml can't be written".into()),
                    view: None,
                    flush,
                },
                settings_matter,
                store: Arc::clone(&store),
                carried: None,
                carried_files: None,
                hold: Arc::clone(&hold),
                opening: None,
                host: speaker,
                facts: Facts::from_iter([("window".to_owned(), true.into())]),
                answer,
            };
            Self {
                directory,
                store,
                _hold: hold,
                held,
                opened,
                saves,
                answers,
                hears,
                leaves: std::thread::spawn(|| leaving.run()),
            }
        }

        /// Up to where it is nobody's.
        fn gone() -> Self {
            let mut window = Self::leaves(false);
            window.saves.send(Ok(())).unwrap();
            assert_eq!(
                window.word(),
                Word::Gone(Facts::from_iter([("window".to_owned(), true.into())]))
            );
            assert_eq!(window.held.load(Ordering::SeqCst), 0);
            window
        }

        fn word(&mut self) -> Word {
            let soon = Instant::now() + cagents::test_timing::EVENTUALLY;
            match self.hears.hear(Some(soon)) {
                Heard::Word(word, _) => word,
                other => panic!("expected a word, not {other:?}"),
            }
        }

        /// The window is this program's, and it can write to it.
        fn assert_kept(self) {
            self.assert_stays(How::Kept);
        }

        /// The window put the change off itself, and can still write to it.
        fn assert_put_off(self) {
            self.assert_stays(How::PutOff);
        }

        fn assert_stays(self, how: How) {
            assert_eq!(self.leaves.join().unwrap().how, how);
            assert_eq!(self.held.load(Ordering::SeqCst), 1);
            self.store.save_window_view("later").unwrap();
        }

        /// This program holds nothing of it any more.
        fn assert_left(self, how: How) {
            assert_eq!(self.leaves.join().unwrap().how, how);
            assert_eq!(self.held.load(Ordering::SeqCst), 0);
            assert!(self.store.save_window_view("later").is_err());
        }
    }

    #[test]
    fn a_window_that_cannot_save_stays() {
        let mut window = Window::leaves(false);
        window.saves.send(Err("the disk is full".into())).unwrap();
        assert_eq!(window.word(), Word::Withdraw);
        window.assert_put_off();

        // A setting the person changed is as good as what is in the workspace.
        let mut window = Window::leaves(true);
        window.saves.send(Ok(())).unwrap();
        assert_eq!(window.word(), Word::Withdraw);
        window.assert_put_off();
    }

    /// The host ends a window that takes longer.
    #[test]
    fn a_window_that_saves_for_too_long_stays() {
        let mut window = Window::leaves_until(Instant::now(), false);
        let _ = window.saves.send(Ok(()));
        assert_eq!(window.word(), Word::Withdraw);
        window.assert_put_off();
    }

    #[test]
    fn a_failed_save_after_the_next_program_failed_does_not_put_off() {
        let window = Window::leaves(false);
        window.answers.send(Answer::Stay).unwrap();
        window.saves.send(Err("the disk is full".into())).unwrap();
        window.assert_kept();
    }

    #[test]
    fn a_window_whose_next_program_failed_meanwhile_stays() {
        let window = Window::leaves(false);
        window.answers.send(Answer::Stay).unwrap();
        window.saves.send(Ok(())).unwrap();
        window.assert_kept();
    }

    #[test]
    fn the_next_program_finds_everything_released() {
        let window = Window::gone();
        let next = open(window.directory.path());
        assert!(!next.recovery_report().dirty_shutdown);
        window.answers.send(Answer::End).unwrap();
        window.assert_left(How::Replaced);
    }

    #[test]
    fn a_window_that_stays_has_everything_as_before() {
        let window = Window::gone();
        window.answers.send(Answer::Stay).unwrap();
        window.assert_kept();

        // Whoever would answer is gone.
        let mut window = Window::gone();
        (window.answers, _) = mpsc::channel();
        window.assert_kept();
    }

    #[test]
    fn a_window_somebody_opened_meanwhile_is_theirs() {
        let window = Window::gone();
        window.opened.store(true, Ordering::SeqCst);
        window.answers.send(Answer::Stay).unwrap();
        window.assert_left(How::Taken);
    }

    /// What this program has in memory builds on what is no longer there.
    #[test]
    fn a_window_its_next_program_wrote_to_is_opened_anew() {
        let window = Window::gone();
        open(window.directory.path())
            .save_workspace(
                &WorkspaceState::default(),
                SnapshotBase {
                    workspace: 0,
                    cards: &BTreeMap::new(),
                },
            )
            .unwrap();
        window.answers.send(Answer::Stay).unwrap();
        window.assert_left(How::Lost { readable: true });
    }

    #[test]
    fn a_window_whose_next_program_raised_the_schema_is_not_for_this_version() {
        let window = Window::gone();
        rusqlite::Connection::open(window.directory.path().join("sessions.sqlite3"))
            .unwrap()
            .pragma_update(None, "user_version", 1_000_000)
            .unwrap();
        window.answers.send(Answer::Stay).unwrap();
        window.assert_left(How::Lost { readable: false });
    }

    #[test]
    fn carried_state_and_files_stay_frozen_after_gone_and_resume_when_kept() {
        for answer in [Answer::End, Answer::Stay] {
            let directory = tempfile::tempdir().unwrap();
            let database = directory.path().join("sessions.sqlite3");
            let store = Arc::new(open(directory.path()));
            let workspace = WorkspaceId::new();
            let (carried, _) = Carried::open(&store, workspace, &["window.places"]);
            let carried = carried.unwrap();
            let files = CarriedFiles::beside(&store);
            carried.keep(CarriedKey::Window, "window.places", &"before");
            let orphan = files.keep(b"orphan").unwrap();
            let orphan_name = orphan.name().to_owned();
            drop(orphan);

            let held = Arc::<AtomicUsize>::default();
            let hold = Arc::new(Hold::taken_with({
                let held = Arc::clone(&held);
                move || {
                    assert_eq!(held.fetch_add(1, Ordering::SeqCst), 0);
                    Ok(Box::new(Lease(Arc::clone(&held))))
                }
            }));
            let (mine, host) = window_words::pair().unwrap();
            let (speaker, _) = window_words::on(mine).unwrap();
            let (_, mut hears) = window_words::on(host).unwrap();
            let (saves, flush) = mpsc::channel();
            let (answers, answer_rx) = mpsc::channel();
            let leaving = Leaving {
                until: Instant::now() + cagents::test_timing::EVENTUALLY,
                save: WorkspaceSave {
                    edits: Vec::new(),
                    settings: Err("settings.toml can't be written".into()),
                    view: None,
                    flush,
                },
                settings_matter: false,
                store: Arc::clone(&store),
                carried: Some(carried.barrier()),
                carried_files: Some(files.clone()),
                hold: Arc::clone(&hold),
                opening: None,
                host: speaker,
                facts: Facts::new(),
                answer: answer_rx,
            };
            let leaves = std::thread::spawn(|| leaving.run());
            saves.send(Ok(())).unwrap();
            let soon = Instant::now() + cagents::test_timing::EVENTUALLY;
            assert!(matches!(
                hears.hear(Some(soon)),
                Heard::Word(Word::Gone(_), _)
            ));

            // While gone, another program holds a file of its own.
            let next_store = open(directory.path());
            let next_files = CarriedFiles::beside(&next_store);
            let next_file = next_files.keep(b"next").unwrap();
            let next_name = next_file.name().to_owned();
            drop(next_store);

            // Late writes and clean-up attempts from the old program do nothing.
            carried.keep(CarriedKey::Window, "window.places", &"late");
            files.clean_up(|| carried.barrier());
            std::thread::sleep(Duration::from_millis(150));
            assert_eq!(
                CarriedState::read(&database)
                    .unwrap()
                    .take::<String>(CarriedKey::Window, "window.places"),
                Some(("before".to_owned(), false))
            );
            assert!(directory.path().join("carried").join(&next_name).is_file());
            assert!(
                directory
                    .path()
                    .join("carried")
                    .join(&orphan_name)
                    .is_file()
            );

            drop(next_file);
            drop(next_files);
            answers.send(answer).unwrap();
            let left = leaves.join().unwrap();
            match answer {
                Answer::End => {
                    assert_eq!(left.how, How::Replaced);
                    assert!(!carried.flush(Duration::from_millis(100)));
                    assert!(directory.path().join("carried").join(&next_name).is_file());
                }
                Answer::Stay => {
                    assert_eq!(left.how, How::Kept);
                    assert!(carried.flush(Duration::from_secs(5)));
                    assert_eq!(
                        CarriedState::read(&database)
                            .unwrap()
                            .take::<String>(CarriedKey::Window, "window.places"),
                        Some(("late".to_owned(), false))
                    );
                    files.clean_up(|| carried.barrier());
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while directory.path().join("carried").join(&orphan_name).exists() {
                        assert!(Instant::now() < deadline, "clean-up did not resume");
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }
    }
}
