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

/// Said of a draft that was being sent as its chat or window closed.
pub(super) const MAY_HAVE_ARRIVED: &str = "This was being sent when it was last open, so it may have arrived. Check the chat before you send it again.";

/// The composer's notes: one about the last try, which is shown while it
/// lasts, that the draft may have been sent already, and one about a lasting
/// state of the pane, each shown when those before it have nothing to say.
#[derive(Debug, Default)]
pub(super) struct Notes {
    /// Why the last thing tried here didn't happen, and the draft it
    /// answered.
    attempt: Option<(String, Answers)>,
    /// Whether that thing was sending the draft.
    pub(super) declined: bool,
    /// The attachment insert the try started, which the note outlasts:
    /// what lands answers the same try (see [`Runtime::completing`]).
    insert: Option<draft_input::InputId>,
    /// The message in the draft that the conversation may have. Kept apart
    /// from `standing`, so that nothing else said of the pane forgets it.
    sent: Option<MaybeSent>,
    /// A state of the pane that outlasts any one try.
    standing: Option<(Standing, String)>,
    /// The states whose notes the reader put away, one of each kind.
    dismissed: Vec<Standing>,
}

/// A message in the draft that was being sent as its chat or window closed,
/// which the conversation may have. It lasts until the conversation shows the
/// message, or the draft no longer holds it.
#[derive(Debug)]
struct MaybeSent {
    /// Lines the message may consist of: its first, where the draft is known
    /// to begin with it, or else every line put back. None where only its
    /// attachments were.
    lines: Vec<String>,
    /// The draft it was last found in.
    revision: u64,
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
    /// What this new chat starts with in place of the person's choices for
    /// new chats. Picking the agent, model or permissions for it ends what
    /// that settles, as does the choice being offered again.
    Replaced(Vec<crate::new_agents::Replaced>),
    /// The draft's account doesn't list `model`, which the draft keeps, or
    /// has given up for the account's default. Choosing another model or
    /// account ends it, as does a newer list that has the model.
    Unlisted {
        account: AccountId,
        model: String,
        kept: bool,
    },
}

/// Whether `line`, found in `text` at `at`, is there as it was sent. One word,
/// such as "yes", can also be part of another, as in "yesterday". More than a
/// word isn't there by accident, and may have been written on from since.
fn stands_alone(text: &str, at: usize, line: &str) -> bool {
    // Scripts without cases, such as Chinese, don't set words apart.
    let joins = |next: Option<char>| {
        next.is_some_and(|next| next.is_lowercase() || next.is_uppercase() || next.is_numeric())
    };
    line.contains(char::is_whitespace)
        || !joins(text[..at].chars().next_back()) && !joins(text[at + line.len()..].chars().next())
}

/// Said of a Stop for a turn that ended before the Stop arrived, while the
/// agent's next one runs on.
pub(super) const STOP_CAME_LATE: &str =
    "That turn had already ended. Press Stop again to stop the next one.";

impl Runtime {
    /// What the composer says now, if anything.
    pub(super) fn composer_note(&self) -> Option<&str> {
        if let Some(note) = self.attempt_note() {
            return Some(note);
        }
        if self.shows_maybe_sent() {
            return Some(MAY_HAVE_ARRIVED);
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

    /// Whether the draft as it stands was sent and turned away.
    pub(super) fn send_was_declined(&self) -> bool {
        self.composer_notes.declined && self.attempt_note().is_some()
    }

    /// Says why something just tried at the composer didn't happen. It
    /// answers the draft as the update under way leaves it, so a later
    /// change to the draft puts it away.
    pub(super) fn note_attempt(&mut self, note: impl Into<String>) {
        self.composer_notes.attempt = Some((note.into(), Answers::Settling));
        self.composer_notes.declined = false;
        self.composer_notes.insert = None;
    }

    /// Says Stop, pressed again, has nothing to add while the first stop
    /// is on its way, until that stop has gone.
    pub(super) fn note_still_stopping(&mut self, note: impl Into<String>) {
        self.composer_notes.attempt = Some((note.into(), Answers::Stopping));
        self.composer_notes.insert = None;
    }

    /// Says that a Stop stopped nothing, until the draft changes or Stop is
    /// pressed again.
    pub(super) fn note_stop_came_late(&mut self) {
        self.note_attempt(STOP_CAME_LATE);
    }

    /// Puts away what an earlier Stop had to say, now that another goes.
    pub(super) fn forget_late_stop(&mut self) {
        let attempt = &mut self.composer_notes.attempt;
        if attempt
            .as_ref()
            .is_some_and(|(note, _)| note == STOP_CAME_LATE)
        {
            *attempt = None;
        }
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
        // What is written once that message is gone was never sent.
        if !self.may_have_arrived() {
            self.composer_notes.sent = None;
        } else if let Some(sent) = &mut self.composer_notes.sent {
            sent.revision = self.revision;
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

    /// Says that the draft just put back here may have been sent already:
    /// what it begins with where it `leads`, or else some part of it.
    pub(super) fn note_may_have_arrived(&mut self, leads: bool) {
        let text = self.unsent_text();
        let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
        let lines = lines
            .take(if leads { 1 } else { usize::MAX })
            .map(str::to_owned)
            .collect();
        self.composer_notes.sent = Some(MaybeSent {
            lines,
            revision: self.revision,
        });
    }

    /// Whether the draft still holds a message that may have been sent
    /// already. Looking through sent prompts sets the draft aside, with that.
    pub(super) fn may_have_arrived(&self) -> bool {
        self.composer_notes.sent.as_ref().is_some_and(|sent| {
            if sent.lines.is_empty() {
                !self.unsent_attachments().is_empty()
            } else if sent.revision == self.revision {
                true
            } else {
                let text = self.unsent_text();
                sent.lines.iter().any(|line| {
                    text.match_indices(line.as_str())
                        .any(|(at, _)| stands_alone(&text, at, line))
                })
            }
        })
    }

    /// Whether the draft still begins with the message that may have been
    /// sent already.
    pub(super) fn begins_with_maybe_sent(&self) -> bool {
        self.composer_notes
            .sent
            .as_ref()
            .and_then(|sent| sent.lines.first())
            .is_some_and(|line| {
                let text = self.unsent_text();
                let text = text.trim_start();
                text.starts_with(line.as_str()) && stands_alone(text, 0, line)
            })
    }

    /// The conversation shows the message, which has left the draft.
    pub(super) fn end_may_have_arrived(&mut self) {
        self.composer_notes.sent = None;
    }

    /// Whether the composer says that its draft may have been sent already.
    /// A sent prompt shown in its place is another message.
    fn shows_maybe_sent(&self) -> bool {
        self.history.draft().is_none() && self.may_have_arrived()
    }

    /// Says what stands in here for the person's choices for new chats, or
    /// that nothing does any longer. What else holds of the pane is told
    /// first, except that the account doesn't list its model: that can wait,
    /// and what is said here can be what the draft can't start without. It appears only over an empty composer, so it never moves the
    /// text someone is writing.
    pub(super) fn note_replaced(&mut self, replaced: Vec<crate::new_agents::Replaced>) {
        let is_replaced = |state: &Standing| matches!(state, Standing::Replaced(_));
        let shown = self
            .composer_notes
            .standing
            .as_ref()
            .is_some_and(|(state, _)| is_replaced(state));
        if replaced.is_empty() {
            if shown {
                self.composer_notes.standing = None;
            }
            self.composer_notes
                .dismissed
                .retain(|state| !is_replaced(state));
            return;
        }
        let told_first = self.may_have_arrived()
            || self
                .composer_notes
                .standing
                .as_ref()
                .is_some_and(|(state, _)| {
                    !is_replaced(state)
                        && !matches!(state, Standing::Unlisted { .. })
                        && self.still(state)
                });
        if told_first || !shown && self.composer_has_draft() {
            return;
        }
        let note = replaced
            .iter()
            .map(|replaced| replaced.sentence(crate::new_agents::Subject::ThisOne))
            .collect::<Vec<_>>()
            .join(" ");
        self.composer_notes.standing = None;
        self.note_standing(Standing::Replaced(replaced), note);
    }

    /// What the note shown says stands in for the person's choices, the
    /// choice that has to be made before it can start first.
    pub(super) fn noted_replacement(&self) -> Option<&crate::new_agents::Replaced> {
        use crate::new_agents::Replaced;
        if self.attempt_note().is_some() || self.shows_maybe_sent() {
            return None;
        }
        let (Standing::Replaced(replaced), _) = self.composer_notes.standing.as_ref()? else {
            return None;
        };
        replaced
            .iter()
            .find(|replaced| matches!(replaced, Replaced::Permission { used: None, .. }))
            .or_else(|| replaced.first())
            .filter(|_| self.is_draft())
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
        } else if self.shows_maybe_sent() {
            self.composer_notes.sent = None;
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

    /// The draft left as a message, and what the composer said with it. A
    /// draft set aside while a sent prompt goes again stays, as does what may
    /// have been sent of it.
    pub(super) fn clear_composer_notes(&mut self) {
        let sent = self.composer_notes.sent.take();
        self.composer_notes = Notes {
            sent: sent.filter(|_| self.history.draft().is_some()),
            ..Notes::default()
        };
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
            Standing::Replaced(_) => self.is_draft(),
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
