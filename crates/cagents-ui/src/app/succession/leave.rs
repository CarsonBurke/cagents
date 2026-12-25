//! Letting go of a window for another program, and taking it back if that one
//! fails.

use std::{
    sync::{Arc, mpsc},
    time::Duration,
};

use cagents::window_words::{Facts, Speaker, Word};
use cagents_window_store::StateStore;

use super::super::{
    Opening,
    window_state::{SettingsSaved, WorkspaceSave},
};
use crate::take_over::Hold;

/// For the saves, which the host gives a little longer.
const SAVED: Duration = Duration::from_millis(1500);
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
    pub(super) save: WorkspaceSave,
    /// Whether the person changed a setting that isn't on disk. Otherwise a
    /// settings file that can't be written is no reason to stay.
    pub(super) settings_matter: bool,
    pub(super) store: Arc<StateStore>,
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
    /// It is nobody's, and this program can't go on with what is on disk.
    Lost,
    /// Meanwhile somebody opened the window, and has it.
    Taken,
}

impl Leaving {
    pub(super) fn run(self) -> Left {
        let (settings, saved) = self.save.run(SAVED);
        let unsaved = match (&settings, saved) {
            (_, Err(error)) => Some(error),
            (Err(error), Ok(())) if self.settings_matter => Some(error.clone()),
            _ => None,
        };
        let left = |how| Left { settings, how };
        if let Some(error) = unsaved {
            tracing::warn!(%error, "this window keeps its program, as it couldn't save");
            let _ = self.host.say(Word::Withdraw);
            return left(How::Kept);
        }
        // The next program failed before anything was let go.
        if self.answer.try_recv().is_ok() {
            return left(How::Kept);
        }
        let lent = match self.store.lend() {
            Ok(lent) => lent,
            Err(error) => {
                tracing::warn!(%error, "this window keeps its program, as its data stays open");
                let _ = self.host.say(Word::Withdraw);
                return left(How::Kept);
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
            return left(How::Replaced);
        }
        // The lease first: whoever has it may write to the database.
        if let Err(error) = self.hold.take_back() {
            tracing::error!(%error, "this window could not be taken back");
            return left(if cagents::instance::is_already_running(&error) {
                How::Taken
            } else {
                How::Lost
            });
        }
        match lent.take_back() {
            Ok(true) => left(How::Kept),
            Ok(false) => {
                self.hold.let_go();
                left(How::Lost)
            }
            Err(error) => {
                tracing::error!(%error, "this window's data could not be opened again");
                self.hold.let_go();
                left(How::Lost)
            }
        }
    }
}
