//! What the composer says about something tried in its pane that didn't
//! happen: an attachment, a paste, a send or take-back that was refused, or
//! the pane staying in this window.
//!
//! It is about that try, not the conversation, so it is told at the
//! composer, never as a failure. How long it stays depends on what it
//! describes. A refusal of one try answers the draft as the try left it, and
//! goes once the draft changes in any way: typed, recalled, taken back or
//! replaced. One about a waiting message isn't about the draft, so typing
//! leaves it. A state of the pane that outlasts any one try stays until the
//! reader sends, puts it away, or the state ends; one put away isn't raised
//! again while that state lasts.

use super::*;

/// Said of a draft that was being sent as its chat or window closed.
pub(super) const MAY_HAVE_ARRIVED: &str = "This was being sent when it was last open, so it may have arrived. Check the chat before you send it again.";

/// The composer's notes: one about the last try, which is shown while it
/// lasts, that the draft may have been sent already, and those about lasting
/// states of the pane, each shown when those before it have nothing to say.
#[derive(Debug, Default)]
pub(super) struct Notes {
    /// Why the last thing tried here didn't happen, and the draft it
    /// answered.
    attempt: Option<(String, Answers)>,
    /// Whether that thing was sending the draft.
    pub(super) declined: bool,
    /// The draft, by its revision, that didn't go because its chat didn't
    /// connect, where the pane says so elsewhere than here.
    unconnected: Option<u64>,
    /// The attachment insert the try started, which the note outlasts:
    /// what lands answers the same try (see [`Runtime::completing`]).
    insert: Option<draft_input::InputId>,
    /// The message in the draft that the conversation may have. Kept apart
    /// from `standing`, so that nothing else said of the pane forgets it.
    sent: Option<MaybeSent>,
    /// The states of the pane that outlast any one try, the newest first and
    /// one of each kind: a note about one never takes another's place.
    standing: Vec<(Standing, String)>,
    /// The states whose notes the reader put away, one of each kind.
    dismissed: Vec<Standing>,
}

/// A message in the draft that was being sent as its chat or window closed,
/// which the conversation may have. It lasts until the conversation shows the
/// message, or the draft no longer holds it.
#[derive(Debug)]
pub(super) struct MaybeSent {
    /// Lines the message may consist of: its first, where the draft is known
    /// to begin with it, or else every line put back. None where only its
    /// attachments were.
    lines: Vec<String>,
    /// Whether attachments of the draft may be the message, or part of it.
    files: bool,
    /// The live composer revision it was last found in, if verified there.
    revision: Option<u64>,
}

impl MaybeSent {
    /// A mark for attachments alone, such as files carried from a marked draft
    /// onto an edited recalled prompt.
    pub(super) fn files_only() -> Self {
        Self {
            lines: Vec::new(),
            files: true,
            revision: None,
        }
    }

    /// Whether attachments of the draft may be the message, or part of it.
    pub(super) fn has_files(&self) -> bool {
        self.files
    }

    /// Whether `text` or `attachments` still hold the message this marks.
    pub(super) fn holds(&self, text: &str, attachments: &[Attachment]) -> bool {
        (self.files && !attachments.is_empty())
            || self.lines.iter().any(|line| {
                text.match_indices(line.as_str())
                    .any(|(at, _)| stands_alone(text, at, line))
            })
    }

    /// What moves as [`Self::holds`] may, along with its draft.
    pub(super) fn mark(&self) -> (usize, bool, Option<u64>) {
        (self.lines.len(), self.files, self.revision)
    }
}

/// The draft a refusal answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answers {
    /// The draft as the update under way leaves it, whatever it changes
    /// before it ends (see [`Runtime::settle_composer_note`]).
    Settling,
    /// The draft at this revision.
    Revision(u64),
    /// No draft: a message that waits, which stayed as it was. Typing
    /// doesn't change that, so it stays until the next try, a send or
    /// Dismiss.
    Waiting,
    /// No draft: something under way or in the way, which the note goes with.
    While(Cause),
}

/// Visual tone of a note shown above the composer so routine progress and
/// calm informational states don't flash yellow warning chrome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app::chat_ui) enum NoteTone {
    /// Work currently under way (starting a forked/edited chat, loading
    /// earlier messages).
    Progress,
    /// Calm informational state (already stopping, returning to composer,
    /// waiting to reopen, new-chat defaults).
    Info,
    /// Genuine refusal, missing tool, or condition the reader should watch.
    Warning,
}

/// What a note that answers no draft describes, while it lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Cause {
    /// The first stop is on its way.
    Stopping,
    /// A waiting message is already on its way back to the composer.
    Returning,
    /// A waiting message is leaving the queue.
    Recalling,
    /// The held follow-up with this id is being sent.
    Sending(u64),
    /// An earlier command must settle before the chat can reconnect.
    Reopening(u64),
    /// The provider isn't running.
    ProviderStopped,
    /// Earlier messages are being loaded to find the reader's own in.
    FindingOwnMessage,
    /// The chat that takes an edited message is being started.
    StartingEdited,
    /// Another chat is being started from this one, edited or not.
    StartingAnother,
}

impl Cause {
    fn tone(self) -> NoteTone {
        match self {
            Self::FindingOwnMessage | Self::StartingEdited | Self::StartingAnother => {
                NoteTone::Progress
            }
            Self::Stopping | Self::Returning | Self::Reopening(_) => NoteTone::Info,
            Self::Recalling | Self::Sending(_) | Self::ProviderStopped => NoteTone::Warning,
        }
    }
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
    /// An attachment for the draft couldn't be saved while these others were
    /// loading. Writing on doesn't bring it, nor do they; one started since
    /// that lands ends it, as do a send and Dismiss.
    Unattached(Vec<draft_input::InputId>),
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

impl Standing {
    const REPLACED_RANK: u8 = 1;

    /// The order the states are told in. Those that share a rank are told
    /// together.
    fn rank(&self) -> u8 {
        match self {
            Self::Unshared | Self::Held(_) | Self::SendAgain | Self::Unattached(_) => 0,
            Self::Replaced(_) => Self::REPLACED_RANK,
            Self::Unlisted { .. } => 2,
        }
    }

    fn same_kind(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }

    fn tone(&self) -> NoteTone {
        match self {
            Self::Replaced(replaced) => {
                if replaced.iter().any(|item| {
                    matches!(
                        item,
                        crate::new_agents::Replaced::Permission { used: None, .. }
                    )
                }) {
                    NoteTone::Warning
                } else {
                    NoteTone::Info
                }
            }
            Self::Unshared
            | Self::Held(_)
            | Self::SendAgain
            | Self::Unattached(_)
            | Self::Unlisted { .. } => NoteTone::Warning,
        }
    }
}

impl Notes {
    /// `note` is what is said of `state`, in place of what was said of the
    /// last state of its kind.
    fn stand(&mut self, state: Standing, note: String) {
        self.standing.retain(|(held, _)| !held.same_kind(&state));
        self.standing.insert(0, (state, note));
    }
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
        self.composer_note_lines().next()
    }

    /// All the composer says now. Only states of the pane that hold together
    /// are told together, each its own line.
    pub(super) fn composer_note_lines(&self) -> impl Iterator<Item = &str> {
        let alone = self
            .attempt_note()
            .or_else(|| self.shows_maybe_sent().then_some(MAY_HAVE_ARRIVED));
        let standing = alone.is_none().then(|| self.shown_standing());
        alone.into_iter().chain(
            standing
                .into_iter()
                .flatten()
                .map(|(_, note)| note.as_str()),
        )
    }

    /// The lasting states the composer tells of once nothing goes before
    /// them. What the person has to act on is told together; what a new chat
    /// starts with waits for that, and what its account lacks for both.
    fn shown_standing(&self) -> impl Iterator<Item = &(Standing, String)> {
        let first = self
            .composer_notes
            .standing
            .iter()
            .filter(|(state, _)| self.still(state))
            .map(|(state, _)| state.rank())
            .min();
        self.composer_notes
            .standing
            .iter()
            .filter(move |(state, _)| Some(state.rank()) == first && self.still(state))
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

    /// The visual tone of what [`Self::composer_note_lines`] currently shows.
    pub(in crate::app::chat_ui) fn composer_note_tone(&self) -> NoteTone {
        if let Some((_, answers)) = self.active_attempt() {
            return match answers {
                Answers::While(cause) => cause.tone(),
                Answers::Settling | Answers::Revision(_) | Answers::Waiting => NoteTone::Warning,
            };
        }
        if self.shows_maybe_sent() {
            return NoteTone::Warning;
        }
        self.shown_standing()
            .next()
            .map_or(NoteTone::Warning, |(state, _)| state.tone())
    }

    /// The refusal of the last try, while the draft is still as it was tried.
    fn active_attempt(&self) -> Option<(&str, Answers)> {
        self.composer_notes
            .attempt
            .as_ref()
            .filter(|(_, answers)| match answers {
                Answers::Settling => true,
                Answers::Revision(revision) => *revision == self.revision,
                Answers::Waiting => true,
                Answers::While(cause) => self.lasts(*cause),
            })
            .map(|(note, answers)| (note.as_str(), *answers))
    }

    /// The refusal of the last try, while the draft is still as it was tried.
    fn attempt_note(&self) -> Option<&str> {
        self.active_attempt().map(|(note, _)| note)
    }

    /// Why the draft as it stands was turned away when it was sent, didn't go
    /// because its chat didn't connect, or is to be sent again.
    pub(super) fn declined_send_note(&self) -> Option<&str> {
        let declined = self.composer_notes.declined && self.attempt_note().is_some();
        let again = || {
            self.composer_notes
                .standing
                .iter()
                .any(|(state, _)| matches!(state, Standing::SendAgain) && self.still(state))
        };
        (declined || again())
            .then(|| self.composer_note())
            .flatten()
            .or_else(|| {
                (self.composer_notes.unconnected == Some(self.revision))
                    .then_some(draft_start::NOT_CONNECTED_NOT_SENT)
            })
    }

    /// Records that the draft didn't go because its chat didn't connect,
    /// without saying it at the composer, where something else is said or
    /// the pane's own card does.
    pub(super) fn mark_unconnected_send(&mut self) {
        self.composer_notes.unconnected = Some(self.revision);
    }

    /// Says why something just tried at the composer didn't happen. It
    /// answers the draft as the update under way leaves it, so a later
    /// change to the draft puts it away.
    pub(super) fn note_attempt(&mut self, note: impl Into<String>) {
        self.composer_notes.attempt = Some((note.into(), Answers::Settling));
        self.composer_notes.declined = false;
        self.composer_notes.insert = None;
    }

    /// Takes back `note`, said of an earlier try: another one got it done.
    pub(super) fn withdraw_attempt(&mut self, note: &str) {
        self.composer_notes
            .attempt
            .take_if(|(attempt, _)| attempt == note);
    }

    /// Says why a try got nothing done because of `cause`, for as long as
    /// that lasts: Stop pressed again while the first stop is on its way.
    pub(super) fn note_while(&mut self, cause: Cause, note: impl Into<String>) {
        self.composer_notes.attempt = Some((note.into(), Answers::While(cause)));
        self.composer_notes.declined = false;
        self.composer_notes.insert = None;
    }

    /// Says why a waiting message stayed as it was. It isn't about the draft,
    /// so what is typed meanwhile leaves it to be read.
    pub(super) fn note_waiting_message(&mut self, note: impl Into<String>) {
        self.composer_notes.attempt = Some((note.into(), Answers::Waiting));
        self.composer_notes.declined = false;
        self.composer_notes.insert = None;
    }

    /// Something else is tried with the waiting messages, which what was said
    /// of the last try no longer answers.
    pub(super) fn drop_waiting_message_note(&mut self) {
        self.composer_notes
            .attempt
            .take_if(|(_, answers)| *answers == Answers::Waiting);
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
            Some((_, Answers::While(cause))) => {
                let cause = *cause;
                if !self.lasts(cause) {
                    self.composer_notes.attempt = None;
                }
            }
            _ => {}
        }
        // What is written once that message is gone was never sent.
        if !self.draft_may_have_arrived() {
            self.composer_notes.sent = None;
        } else if self.history.draft().is_none()
            && let Some(sent) = &mut self.composer_notes.sent
        {
            sent.revision = Some(self.revision);
        }
        for waiting in self.history.set_aside_mut() {
            waiting
                .mark
                .take_if(|sent| !sent.holds(&waiting.prompt.text, &waiting.prompt.attachments));
        }
    }

    /// Says what holds of the pane while `state` lasts, unless the reader
    /// already put away what it said about the same state.
    pub(super) fn note_standing(&mut self, state: Standing, note: impl Into<String>) {
        if !self.composer_notes.dismissed.contains(&state) {
            self.composer_notes.stand(state, note.into());
        }
    }

    /// Says what holds of the pane while `state` lasts, even if the reader
    /// put away what was said of it before: this is a new occurrence.
    pub(super) fn renew_standing(&mut self, state: Standing, note: impl Into<String>) {
        let notes = &mut self.composer_notes;
        notes.dismissed.retain(|dismissed| *dismissed != state);
        notes.stand(state, note.into());
    }

    /// Updates a note that is still owed without bringing a dismissed one back.
    pub(super) fn update_standing_note(
        &mut self,
        state: Standing,
        note: impl Into<String>,
    ) -> bool {
        let held = self
            .composer_notes
            .standing
            .iter_mut()
            .find(|(held, _)| *held == state);
        let Some((_, text)) = held else {
            return false;
        };
        *text = note.into();
        true
    }

    /// `state` no longer holds, so what was said of it goes.
    pub(super) fn end_standing(&mut self, state: &Standing) {
        let notes = &mut self.composer_notes;
        notes.standing.retain(|(held, _)| held != state);
        notes.dismissed.retain(|dismissed| dismissed != state);
    }

    /// Attachment `landed` is in the draft. Started after another couldn't be
    /// saved, it is the person's answer to that.
    pub(super) fn end_unattached(&mut self, landed: draft_input::InputId) {
        self.composer_notes.standing.retain(|(state, _)| {
            !matches!(state, Standing::Unattached(loading) if !loading.contains(&landed))
        });
    }

    /// Says that the draft just put back here may have been sent already:
    /// what it begins with where it `leads`, or else some part of it.
    pub(super) fn note_may_have_arrived(&mut self, leads: bool) {
        self.composer_notes.sent = None;
        let text = self.unsent_text();
        let files = !self.unsent_attachments().is_empty();
        self.note_returned_may_have_arrived(&text, files, leads);
    }

    /// The same of `text`, just put back ahead of what the draft held, and of
    /// the `files` that came with it. What was already in doubt stays so.
    pub(super) fn note_returned_may_have_arrived(&mut self, text: &str, files: bool, leads: bool) {
        let held = self.draft_may_have_arrived();
        let held = self.composer_notes.sent.take().filter(|_| held);
        let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
        let mut lines: Vec<String> = lines
            .take(if leads { 1 } else { usize::MAX })
            .map(str::to_owned)
            .collect();
        let mut files = lines.is_empty() || (files && !leads);
        if let Some(held) = held {
            lines.extend(held.lines);
            files |= held.files;
        }
        self.composer_notes.sent = Some(MaybeSent {
            lines,
            files,
            revision: self.history.draft().is_none().then_some(self.revision),
        });
    }

    /// Whether the live composer currently holds attachments that may have been
    /// sent already.
    pub(super) fn live_maybe_sent_files(&self) -> bool {
        !self.attachments.is_empty()
            && self
                .composer_notes
                .sent
                .as_ref()
                .is_some_and(MaybeSent::has_files)
    }

    /// Takes the current draft's maybe-sent mark when its text or files still
    /// hold that message, clearing its cached revision so it can wait aside.
    pub(super) fn take_live_maybe_sent(&mut self) -> Option<MaybeSent> {
        let holds = self.draft_may_have_arrived();
        let mut sent = self.composer_notes.sent.take().filter(|_| holds)?;
        sent.revision = None;
        Some(sent)
    }

    /// Gives the live draft `sent`, without caching the current revision so an
    /// edit about to run on it is still checked against it.
    pub(super) fn adopt_maybe_sent(&mut self, mut sent: MaybeSent) {
        sent.revision = None;
        self.composer_notes.sent = Some(sent);
    }

    /// Sets the live draft's maybe-sent mark to `sent` after restoring it into
    /// the composer at the current revision.
    pub(super) fn restore_maybe_sent(&mut self, sent: Option<MaybeSent>) {
        self.composer_notes.sent = sent.map(|mut sent| {
            sent.revision = Some(self.revision);
            sent
        });
    }

    /// Merges a set-aside draft's maybe-sent mark ahead of what the current
    /// draft already holds in doubt.
    pub(super) fn merge_maybe_sent(&mut self, sent: Option<MaybeSent>) {
        let Some(mut returned) = sent else {
            return;
        };
        let held = self.draft_may_have_arrived();
        if let Some(held) = self.composer_notes.sent.take().filter(|_| held) {
            returned.lines.extend(held.lines);
            returned.files |= held.files;
        }
        returned.revision = Some(self.revision);
        self.composer_notes.sent = Some(returned);
    }

    /// What moves as [`Self::may_have_arrived`] may, along with the draft.
    pub(super) fn maybe_sent_mark(&self) -> Option<(usize, bool, Option<u64>)> {
        self.composer_notes.sent.as_ref().map(MaybeSent::mark)
    }

    /// Whether the current (or parked) draft still holds a message that may
    /// have been sent already.
    pub(super) fn draft_may_have_arrived(&self) -> bool {
        self.composer_notes.sent.as_ref().is_some_and(|sent| {
            if sent.files && !self.unsent_attachments().is_empty() {
                true
            } else if self.history.draft().is_none() && sent.revision == Some(self.revision) {
                !sent.lines.is_empty()
            } else {
                let text = self.unsent_text();
                sent.holds(&text, self.unsent_attachments())
            }
        })
    }

    /// Whether any waiting draft set aside behind an edited prompt still holds
    /// a message that may have been sent already.
    pub(super) fn set_aside_may_have_arrived(&self) -> bool {
        self.history.set_aside().iter().any(|waiting| {
            waiting
                .mark
                .as_ref()
                .is_some_and(|sent| sent.holds(&waiting.prompt.text, &waiting.prompt.attachments))
        })
    }

    /// Whether any unsent draft here — the current one or one waiting aside —
    /// still holds a message that may have been sent already.
    pub(super) fn may_have_arrived(&self) -> bool {
        self.draft_may_have_arrived() || self.set_aside_may_have_arrived()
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

    /// Whether the composer says that what it shows may have been sent
    /// already. A sent prompt or refused submission shown in its place is
    /// another message; a waiting draft shown by a walk speaks for itself.
    fn shows_maybe_sent(&self) -> bool {
        if self.history.draft().is_none() {
            self.draft_may_have_arrived()
        } else {
            self.history.recalled_set_aside().is_some_and(|waiting| {
                waiting.mark.as_ref().is_some_and(|sent| {
                    sent.holds(&waiting.prompt.text, &waiting.prompt.attachments)
                })
            })
        }
    }

    /// Says what stands in here for the person's choices for new chats, or
    /// that nothing does any longer. What else holds of the pane is told
    /// first, except that the account doesn't list its model: that can wait,
    /// and what is said here can be what the draft can't start without. It
    /// appears only over an empty composer, so it never moves the text
    /// someone is writing.
    pub(super) fn note_replaced(&mut self, replaced: Vec<crate::new_agents::Replaced>) {
        let is_replaced = |state: &Standing| matches!(state, Standing::Replaced(_));
        let notes = &mut self.composer_notes;
        if replaced.is_empty() {
            notes.standing.retain(|(state, _)| !is_replaced(state));
            notes.dismissed.retain(|state| !is_replaced(state));
            return;
        }
        let told = notes.standing.iter().any(|(state, _)| is_replaced(state));
        let told_first = self.may_have_arrived()
            || self
                .shown_standing()
                .any(|(state, _)| state.rank() < Standing::REPLACED_RANK);
        if !told && (told_first || self.composer_has_draft()) {
            return;
        }
        let note = replaced
            .iter()
            .map(|replaced| replaced.sentence())
            .collect::<Vec<_>>()
            .join(" ");
        self.composer_notes
            .standing
            .retain(|(state, _)| !is_replaced(state));
        self.note_standing(Standing::Replaced(replaced), note);
    }

    /// What the note shown says stands in for the person's choices, the
    /// choice that has to be made before it can start first.
    pub(super) fn noted_replacement(&self) -> Option<&crate::new_agents::Replaced> {
        use crate::new_agents::Replaced;
        if self.attempt_note().is_some() || self.shows_maybe_sent() {
            return None;
        }
        let (Standing::Replaced(replaced), _) = self.shown_standing().next()? else {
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
        if let Some((state, note)) = unlisted {
            self.note_standing(state, note);
            return;
        }
        let is_unlisted = |state: &Standing| matches!(state, Standing::Unlisted { .. });
        let notes = &mut self.composer_notes;
        notes.standing.retain(|(state, _)| !is_unlisted(state));
        notes.dismissed.retain(|state| !is_unlisted(state));
    }

    /// Puts away everything shown, without what it said happening again for
    /// the same states.
    pub(super) fn dismiss_composer_note(&mut self) {
        if self.attempt_note().is_some() {
            let note = self.composer_notes.attempt.take();
            // Where they are is where they want to stay.
            if let Some((_, Answers::While(Cause::FindingOwnMessage))) = note {
                self.stay_from_own_message();
            }
        } else if self.shows_maybe_sent() {
            if let Some(waiting) = self.history.recalled_set_aside_mut() {
                waiting.mark = None;
            } else {
                self.composer_notes.sent = None;
            }
        } else {
            let shown: Vec<Standing> = self
                .shown_standing()
                .map(|(state, _)| state.clone())
                .collect();
            let notes = &mut self.composer_notes;
            for state in shown {
                notes.standing.retain(|(held, _)| *held != state);
                // Held follow-ups put away before are no longer these.
                notes.dismissed.retain(|other| !other.same_kind(&state));
                notes.dismissed.push(state);
            }
        }
    }

    /// The draft left as a message, and what the composer said with it. A
    /// draft set aside while a sent prompt goes again stays, as does what may
    /// have been sent of it.
    pub(super) fn clear_composer_notes(&mut self) {
        self.unsent_by_start = None;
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

    /// Puts away why the draft wasn't sent: the chat was in no state to take
    /// it, and no longer is in that one.
    pub(super) fn withdraw_declined_send(&mut self) {
        if std::mem::take(&mut self.composer_notes.declined) {
            self.drop_attempt_note();
        }
    }

    /// Puts away what answered an earlier send, such as a refused account
    /// switch, once sending again is under way or no longer the way on.
    pub(super) fn withdraw_send_answer(&mut self) {
        self.error
            .take_if(|error| chat::failure::answers_one_send(error));
        self.composer_notes
            .attempt
            .take_if(|(note, _)| chat::failure::answers_one_send(note));
    }

    /// Whether what a note about `cause` says is still so.
    fn lasts(&self, cause: Cause) -> bool {
        match cause {
            Cause::Stopping => {
                self.snapshot.stopping()
                    || self.commands.stopping()
                    || (self.stop_on_return.is_some() && self.reconnects_quietly())
            }
            Cause::Returning | Cause::Recalling => self.awaits_recall(),
            Cause::Sending(id) => self.followup_sending(id),
            Cause::Reopening(id) => self
                .commands
                .pending_change()
                .is_some_and(|pending| pending.id == id),
            Cause::ProviderStopped => self.provider_stopped(),
            Cause::FindingOwnMessage => self.loads_for_own_message(),
            Cause::StartingEdited => self.starting_edited(),
            Cause::StartingAnother => self.wakes_to_edit() || self.copy_under_way(),
        }
    }

    /// Whether `state` still holds of this pane.
    fn still(&self, state: &Standing) -> bool {
        match state {
            Standing::Unshared | Standing::Unattached(_) => true,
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
