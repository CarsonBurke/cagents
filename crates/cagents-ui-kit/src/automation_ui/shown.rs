//! What the pane shows, for the window's next process to show it again.

use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct Shown {
    commands: bool,
    /// The runs of every automation, rather than the automations.
    history: bool,
    automation: Option<Uuid>,
    run: Option<Uuid>,
    /// What the list of automations is searched for.
    search: String,
    form: Option<Form>,
}

/// An open form. What is written in it is kept apart; see [`State::unsent`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
struct Form {
    /// The automation it edits, unless it is for a new one.
    automation: Option<Uuid>,
    /// The key of the built-in that a new one begins as.
    builtin: Option<String>,
}

impl Shown {
    /// Whether it is no more than any pane that opens shows.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// This page without what is searched for in the list, which filters the
    /// same page rather than opening another.
    pub fn without_search(mut self) -> Self {
        self.search.clear();
        self
    }
}

/// What the pane is yet to show of what it showed in the window's last
/// process.
#[derive(Clone, Debug)]
pub struct Returning {
    to: Shown,
    /// What was last asked for. The daemon refused it if it still isn't shown
    /// once nothing is being read.
    asked: Option<Uuid>,
}

impl State {
    pub fn shown(&self) -> Shown {
        if self.shows_commands() {
            // Leaving them shows the list of automations or of runs.
            return Shown {
                commands: true,
                ..Shown::default()
            };
        }
        if let Some(returning) = &self.returning {
            return returning.to.clone();
        }
        let reading = match self.pending {
            Some((_, Pending::Show { id })) => Some(id),
            _ => None,
        };
        Shown {
            commands: false,
            history: self.is_all_history(),
            automation: (self.selected.as_ref().map(|selected| selected.id)).or(reading),
            run: self.run.as_ref().map(|run| run.firing.id),
            search: self.search.clone(),
            form: self.draft.as_ref().map(|draft| Form {
                automation: draft.base.map(|(id, _)| id),
                builtin: (draft.base.is_none())
                    .then(|| Some(draft.builtin.as_ref()?.key.clone()))
                    .flatten(),
            }),
        }
    }

    pub fn hash_shown(&self, state: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        if self.shows_commands() {
            0u8.hash(state);
            return;
        }
        if let Some(returning) = &self.returning {
            1u8.hash(state);
            returning.to.hash(state);
            return;
        }
        2u8.hash(state);
        let reading = match self.pending {
            Some((_, Pending::Show { id })) => Some(id),
            _ => None,
        };
        self.is_all_history().hash(state);
        (self.selected.as_ref().map(|selected| selected.id))
            .or(reading)
            .hash(state);
        self.run.as_ref().map(|run| run.firing.id).hash(state);
        self.search.hash(state);
        match self.draft.as_ref() {
            None => false.hash(state),
            Some(draft) => {
                true.hash(state);
                draft.base.map(|(id, _)| id).hash(state);
                (draft.base.is_none())
                    .then(|| draft.builtin.as_ref().map(|builtin| builtin.key.as_str()))
                    .flatten()
                    .hash(state);
            }
        }
    }

    /// Has the pane show `shown` again, a step at a time as
    /// [`Self::take_step`] says, unless the person chooses anything in it
    /// before that.
    pub fn show_again(&mut self, shown: Shown) {
        if shown.commands {
            self.show_commands();
        } else if !shown.is_default() {
            self.search.clone_from(&shown.search);
            self.returning = Some(Returning {
                to: shown,
                asked: None,
            });
        }
    }

    pub fn is_returning(&self) -> bool {
        self.returning.is_some()
    }

    /// The next thing to do to show what the pane is to show again, and what
    /// is left after it, which goes to [`Self::return_to`] once it is done.
    pub fn take_step(&mut self) -> Option<(Action, Option<Returning>)> {
        if self.pending.is_some() {
            return None;
        }
        let mut returning = self.returning.take()?;
        let to = &returning.to;
        // Opening one leaves the runs of them all.
        let automation = to.automation.filter(|_| !to.history);
        let (action, asked) = if to.history && !self.is_all_history() {
            (Action::AllHistory, None)
        } else if let Some(id) = automation
            && self.selected.as_ref().map(|selected| selected.id) != Some(id)
        {
            (Action::Select(id), Some(id))
        } else if let Some(id) = to.run
            && self.run.as_ref().map(|run| run.firing.id) != Some(id)
        {
            (Action::Run(id), Some(id))
        } else {
            let form = to.form.as_ref()?;
            let action = match (form.automation, &form.builtin) {
                (Some(id), _) if automation == Some(id) => Action::Edit,
                (Some(_), _) => return None,
                (None, None) => Action::New,
                (None, Some(key)) => {
                    let mut known = builtin::KEYS.iter().copied();
                    Action::AddBuiltin(known.find(|known| known == key)?)
                }
            };
            return Some((action, None));
        };
        if asked.is_some() && asked == returning.asked {
            return None;
        }
        returning.asked = asked;
        Some((action, Some(returning)))
    }

    /// Goes on with what [`Self::take_step`] left.
    pub fn return_to(&mut self, returning: Option<Returning>) {
        self.returning = returning;
    }
}
