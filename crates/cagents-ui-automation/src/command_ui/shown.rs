//! What the view shows, for the window's next process to show it again.

use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct Shown {
    command: Option<Uuid>,
    form: Option<Form>,
}

/// An open form. What is written in it is kept apart; see [`State::unsent`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
struct Form {
    /// The command it edits, unless it is for a new one.
    command: Option<Uuid>,
}

impl Shown {
    /// Whether it is no more than any pane that opens shows.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// What the view is yet to show of what it showed in the window's last
/// process.
#[derive(Clone, Debug)]
pub struct Returning {
    to: Shown,
    /// Whether the command was asked for. The daemon refused it if it still
    /// isn't shown once nothing is being read.
    asked: bool,
}

impl State {
    pub fn shown(&self) -> Shown {
        if let Some(returning) = &self.returning {
            return returning.to.clone();
        }
        Shown {
            command: self.open_command(),
            form: self.draft.as_ref().map(|draft| Form {
                command: draft.base.map(|(id, _)| id),
            }),
        }
    }

    pub fn hash_shown(&self, state: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        if let Some(returning) = &self.returning {
            0u8.hash(state);
            returning.to.hash(state);
            return;
        }
        1u8.hash(state);
        self.open_command().hash(state);
        self.draft
            .as_ref()
            .map(|draft| draft.base.map(|(id, _)| id))
            .hash(state);
    }

    /// Has the view show `shown` again, a step at a time as
    /// [`Self::take_step`] says, unless the person chooses anything in it
    /// before that.
    pub fn show_again(&mut self, shown: Shown) {
        self.returning = (!shown.is_default()).then_some(Returning {
            to: shown,
            asked: false,
        });
    }

    pub fn is_returning(&self) -> bool {
        self.returning.is_some()
    }

    /// The next thing to do to show what the view is to show again, and what
    /// is left after it, which goes to [`Self::return_to`] once it is done.
    pub fn take_step(&mut self) -> Option<(Action, Option<Returning>)> {
        if self.pending.is_some() {
            return None;
        }
        let mut returning = self.returning.take()?;
        let to = &returning.to;
        let open = match &self.open {
            Open::Command(command) => Some(command.id),
            _ => None,
        };
        if let Some(id) = to.command
            && open != Some(id)
        {
            if returning.asked {
                return None;
            }
            returning.asked = true;
            return Some((Action::Select(id), Some(returning)));
        }
        let form = to.form.as_ref()?;
        match form.command {
            None => Some((Action::New, None)),
            Some(id) if open == Some(id) => Some((Action::Edit, None)),
            Some(_) => None,
        }
    }

    /// Goes on with what [`Self::take_step`] left.
    pub fn return_to(&mut self, returning: Option<Returning>) {
        self.returning = returning;
    }
}
