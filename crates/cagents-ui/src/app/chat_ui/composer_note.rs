//! What the composer says about something tried in its pane that didn't
//! happen: an attachment, a paste, a send or take-back that was refused, or
//! the pane staying in this window.
//!
//! It is about that try, not the conversation, so it is told at the
//! composer, never as a failure. How long it stays depends on what it
//! describes. A refusal of one try answers the draft as the try left it, and
//! goes once the draft changes in any way: typed, recalled, taken back or
//! replaced. A state of the pane that outlasts any one try stays until the
//! reader sends, puts it away, or the state ends; one put away isn't raised
//! again while that state lasts.

use super::*;

/// The composer's notes: one about the last try, which is shown while it
/// lasts, and one about a lasting state of the pane, shown otherwise.
#[derive(Debug, Default)]
pub(super) struct Notes {
    /// Why the last thing tried here didn't happen, and the draft it
    /// answered.
    attempt: Option<(String, Answers)>,
    /// The attachment insert the try started, which the note outlasts:
    /// what lands answers the same try (see [`Runtime::completing`]).
    insert: Option<draft_input::InputId>,
    /// A state of the pane that outlasts any one try.
    standing: Option<(Standing, String)>,
    /// The states whose notes the reader put away, one of each kind.
    dismissed: Vec<Standing>,
}

/// The draft a refusal answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answers {
    /// The draft as the update under way leaves it, whatever it changes
    /// before it ends (see [`Runtime::settle_composer_note`]).
    Settling,
    /// The draft at this revision.
    Revision(u64),
    /// No draft: Stop pressed again while the first stop is on its way. The
    /// note goes once that stop has reached the provider.
    Stopping,
}

/// A state of the pane the composer tells of until it ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Standing {
    /// The pane couldn't be shared with the reader's other windows. It stays
    /// true of the pane, so only a send or Dismiss puts it away.
    Unshared,
    /// The held follow-ups with these ids, in order, can't go out as they
    /// are. Taking one back, or another joining them, ends it.
    Held(Vec<u64>),
    /// A send that waited for an attachment was given up, because the draft
    /// changed under it. The message stays for the reader to send again,
    /// which ends it, as taking the draft away does.
    SendAgain,
    /// The draft's account doesn't list `model`, which the draft keeps, or
    /// has given up for the account's default. Choosing another model or
    /// account ends it, as does a newer list that has the model.
    Unlisted {
        account: AccountId,
        model: String,
        kept: bool,
    },
}

impl Runtime {
    /// What the composer says now, if anything.
    pub(super) fn composer_note(&self) -> Option<&str> {
        if let Some(note) = self.attempt_note() {
            return Some(note);
        }
        self.composer_notes
            .standing
            .as_ref()
            .filter(|(state, _)| self.still(state))
            .map(|(_, note)| note.as_str())
    }

    /// Runs `finish`, the change to the draft that completes attachment
    /// `insert`, and keeps a note about the try that started it, such as a
    /// drop that left some items out: what lands answers that try rather
    /// than making a new one. A note `finish` sets itself takes its place.
    pub(super) fn completing<T>(
        &mut self,
        insert: draft_input::InputId,
        finish: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let carried = self.attempt_note().is_some() && self.composer_notes.insert == Some(insert);
        let before = self.composer_notes.attempt.clone();
        let result = finish(self);
        if carried
            && self.composer_notes.attempt == before
            && let Some((_, answers)) = &mut self.composer_notes.attempt
        {
            *answers = Answers::Revision(self.revision);
        }
        result
    }

    /// The refusal of the last try, while the draft is still as it was tried.
    fn attempt_note(&self) -> Option<&str> {
        self.composer_notes
            .attempt
            .as_ref()
            .filter(|(_, answers)| match answers {
                Answers::Settling => true,
                Answers::Revision(revision) => *revision == self.revision,
                Answers::Stopping => self.commands.stopping(),
            })
            .map(|(note, _)| note.as_str())
    }

    /// Says why something just tried at the composer didn't happen. It
    /// answers the draft as the update under way leaves it, so a later
    /// change to the draft puts it away.
    pub(super) fn note_attempt(&mut self, note: impl Into<String>) {
        self.composer_notes.attempt = Some((note.into(), Answers::Settling));
        self.composer_notes.insert = None;
    }

    /// Says Stop, pressed again, has nothing to add while the first stop
    /// is on its way, until that stop has gone.
    pub(super) fn note_still_stopping(&mut self, note: impl Into<String>) {
        self.composer_notes.attempt = Some((note.into(), Answers::Stopping));
        self.composer_notes.insert = None;
    }

    /// [`Self::note_attempt`] for a try that also started attachment
    /// `insert`, which the note outlasts.
    pub(super) fn note_inserting_attempt(
        &mut self,
        note: impl Into<String>,
        insert: draft_input::InputId,
    ) {
        self.note_attempt(note);
        self.composer_notes.insert = Some(insert);
    }

    /// Ties a refusal said during an update to the draft that update left,
    /// so what the update itself changed in the draft doesn't put it away.
    /// Runs before and after each chat update.
    pub(super) fn settle_composer_note(&mut self) {
        match &mut self.composer_notes.attempt {
            Some((_, answers @ Answers::Settling)) => *answers = Answers::Revision(self.revision),
            Some((_, Answers::Stopping)) if !self.commands.stopping() => {
                self.composer_notes.attempt = None;
            }
            _ => {}
        }
    }

    /// Says what holds of the pane while `state` lasts, unless the reader
    /// already put away what it said about the same state.
    pub(super) fn note_standing(&mut self, state: Standing, note: impl Into<String>) {
        let notes = &mut self.composer_notes;
        if !notes.dismissed.contains(&state) {
            notes.standing = Some((state, note.into()));
        }
    }

    /// Says what holds of the pane while `state` lasts, even if the reader
    /// put away what was said of it before: this is a new occurrence.
    pub(super) fn renew_standing(&mut self, state: Standing, note: impl Into<String>) {
        let notes = &mut self.composer_notes;
        notes.dismissed.retain(|dismissed| *dismissed != state);
        notes.standing = Some((state, note.into()));
    }

    /// Updates a note that is still owed without bringing a dismissed one back.
    pub(super) fn update_standing_note(
        &mut self,
        state: Standing,
        note: impl Into<String>,
    ) -> bool {
        if let Some((held, text)) = &mut self.composer_notes.standing
            && *held == state
        {
            *text = note.into();
            return true;
        }
        false
    }

    /// `state` no longer holds, so what was said of it goes.
    pub(super) fn end_standing(&mut self, state: &Standing) {
        let notes = &mut self.composer_notes;
        if notes
            .standing
            .as_ref()
            .is_some_and(|(held, _)| held == state)
        {
            notes.standing = None;
        }
        notes.dismissed.retain(|dismissed| dismissed != state);
    }

    /// The model this draft showed when it was moved to `account`, while the
    /// account's default stands in for it.
    pub(super) fn replaced_model(&self, account: &AccountId) -> Option<&String> {
        let (moved_to, model) = self.moved_with_model.as_ref()?;
        (moved_to == account
            && !self.draft_model_chosen
            && self.snapshot.selected_model.is_none()
            && self
                .unlisted_preference
                .as_ref()
                .is_some_and(|(_, wanted, _)| wanted == model))
        .then_some(model)
    }

    /// Says that the draft's account doesn't list its model, or that it no
    /// longer lacks it. What else holds of the pane is told first.
    pub(super) fn note_unlisted_model(&mut self, unlisted: Option<(Standing, String)>) {
        let is_unlisted = |state: &Standing| matches!(state, Standing::Unlisted { .. });
        let notes = &mut self.composer_notes;
        match unlisted {
            Some((state, note)) => {
                let told = notes.standing.take();
                if let Some((held, _)) = &told
                    && !is_unlisted(held)
                    && self.still(held)
                {
                    self.composer_notes.standing = told;
                } else {
                    self.note_standing(state, note);
                }
            }
            None => {
                if notes
                    .standing
                    .as_ref()
                    .is_some_and(|(held, _)| is_unlisted(held))
                {
                    notes.standing = None;
                }
                notes.dismissed.retain(|state| !is_unlisted(state));
            }
        }
    }

    /// Puts away the note shown, without what it said happening again for
    /// the same state.
    pub(super) fn dismiss_composer_note(&mut self) {
        if self.attempt_note().is_some() {
            self.composer_notes.attempt = None;
        } else if self.composer_note().is_some()
            && let Some((state, _)) = self.composer_notes.standing.take()
        {
            // Held follow-ups put away before are no longer these.
            let dismissed = &mut self.composer_notes.dismissed;
            dismissed
                .retain(|other| std::mem::discriminant(other) != std::mem::discriminant(&state));
            dismissed.push(state);
        }
    }

    /// The draft left as a message, and what the composer said with it.
    pub(super) fn clear_composer_notes(&mut self) {
        self.composer_notes = Notes::default();
    }

    /// Puts away a refusal that answered something since replaced, such as
    /// the model or launch it was tried against, leaving lasting states.
    pub(super) fn drop_attempt_note(&mut self) {
        self.composer_notes.attempt = None;
    }

    /// Whether `state` still holds of this pane.
    fn still(&self, state: &Standing) -> bool {
        match state {
            Standing::Unshared => true,
            // Once they are on their way, they could be sent after all.
            Standing::Held(ids) => {
                !self.followups_sending()
                    && ids
                        .iter()
                        .copied()
                        .eq(self.followups.iter().map(|followup| followup.id))
            }
            // A draft taken away, such as by a side question asked from it,
            // leaves nothing to send again.
            Standing::SendAgain => self.composer_has_draft(),
            Standing::Unlisted {
                account,
                model,
                kept,
            } => {
                self.is_draft()
                    && if *kept {
                        self.snapshot.selected_model.as_ref() == Some(model)
                    } else {
                        self.replaced_model(account) == Some(model)
                    }
            }
        }
    }
}
