//! Prompts written to a conversation while a confirmed update held its new
//! turns, saved with the window to go once the conversation reopens.
//!
//! The window that sends them may close before its next save says so, and
//! the one after would then send them again. So each prompt is saved with
//! where the conversation stood when it was held: the reader's last message
//! in it then. A reopened window looks after that message, and in the
//! provider's own queue, for the prompts as they are sent, together and in
//! order; finding them there, it lets them go. Where it cannot tell, it
//! sends them, as a window did before anything was recorded.
//!
//! They were written before anything written in the reopened window, so
//! they are queued ahead of it, unless some of that is already on its way.
use super::*;
use crate::model::{HeldPromptAnchor, UpdateHeldPrompt};

/// How long restored prompts wait for the conversation's latest messages to
/// show before they go regardless: a conversation whose history never loads,
/// or one the reader keeps reading further back in, holds nothing forever.
pub(super) const RESTORED_PATIENCE: Duration = Duration::from_secs(15);

/// Where a prompt an earlier window saved for an update stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Restored {
    /// An earlier window may have sent it before it closed, and this one
    /// has yet to look.
    Unchecked,
    /// This window's to send: the conversation does not show it, or cannot
    /// show whether it has it.
    Checked,
}

/// Restored prompts waiting for the conversation's latest messages.
pub(super) struct RestoredWait {
    pub(super) since: Instant,
    /// Whether a look back is already scheduled.
    pub(super) rechecking: bool,
}

/// What looking for restored prompts in the conversation came to.
pub(super) enum Settled {
    /// Nothing waits on the look: none needed one, or each is now this
    /// window's to send.
    Unchanged,
    /// The conversation's latest messages are not in view yet; the task
    /// looks again once the patience for them runs out.
    Waiting(Task<Message>),
    /// The conversation already has them, so they were let go.
    Dropped,
}

impl Runtime {
    /// Where the conversation stands for a prompt held now, or none where
    /// nothing in view can show later whether it arrived: the conversation's
    /// latest messages are out of view, or something of the reader's that
    /// may still arrive, which could read the same, is on its way.
    pub(super) fn held_prompt_anchor(&self) -> Option<HeldPromptAnchor> {
        if !self.commands.is_idle()
            || self.commands.outgoing().next().is_some()
            || !self.commands.unconfirmed().is_empty()
        {
            return None;
        }
        let snapshot = self.latest_snapshot();
        if snapshot.history_loading || snapshot.has_later || !snapshot.queued_messages.is_empty() {
            return None;
        }
        let last_user = match user_messages(&snapshot).next_back() {
            Some((id, _)) => Some(id.to_owned()),
            None if snapshot.has_earlier => return None,
            None => None,
        };
        HeldPromptAnchor::new(&self.session, last_user)
    }

    /// The held follow-ups saved to send on their own once the conversation
    /// reopens, in the order they were written: every one while an update
    /// `holds` its turns, and otherwise those an earlier window saved, until
    /// they are sent. One saved before keeps the anchor it was saved with.
    pub(super) fn update_held_prompts(&self, holds: bool) -> Vec<UpdateHeldPrompt> {
        let mut now = None;
        let mut held = Vec::new();
        for followup in &self.followups {
            if !holds && followup.restored.is_none() {
                continue;
            }
            let anchor = match (&followup.anchor, followup.restored) {
                (Some(anchor), _) => Some(anchor.clone()),
                (None, Some(_)) => None,
                // Not yet sent, as it is still held here: where the
                // conversation stands now precedes it as well.
                (None, None) => now.get_or_insert_with(|| self.held_prompt_anchor()).clone(),
            };
            held.push(UpdateHeldPrompt {
                text: followup.text.clone(),
                attachments: followup.attachments.clone(),
                anchor,
            });
        }
        held
    }

    /// [`Self::persistent_draft`] without the follow-ups
    /// [`Self::update_held_prompts`] saves to send on their own.
    pub(super) fn persistent_draft_without_update_held(
        &self,
        holds: bool,
    ) -> (String, Vec<Attachment>) {
        self.unsent_with(self.queued.as_ref(), |followup| {
            !holds && followup.restored.is_none()
        })
    }

    /// Queues prompts an earlier window saved while an update held them.
    ///
    /// They were written before anything written in this window, so they
    /// take their place after any saved before them and ahead of the rest,
    /// which make room in the order written. Once anything here is on its
    /// way they can no longer go ahead of it, and follow what is held.
    pub(super) fn hold_update_prompts(&mut self, held: Vec<UpdateHeldPrompt>) {
        if held.is_empty() {
            return;
        }
        let count = held.len() as u64;
        let on_its_way = !self.commands.is_idle()
            || self.commands.outgoing().next().is_some()
            || !self.commands.unconfirmed().is_empty();
        let at = if on_its_way {
            self.followups.len()
        } else {
            self.followups
                .iter()
                .position(|followup| followup.restored.is_none())
                .unwrap_or(self.followups.len())
        };
        let first = self
            .followups
            .get(at)
            .map_or(self.next_written, |followup| followup.id);
        for followup in &mut self.followups[at..] {
            followup.id += count;
        }
        for guard in &mut self.resume_guards {
            if guard.id >= first {
                guard.id += count;
            }
        }
        self.next_written += count;
        let restored = held.into_iter().zip(first..).map(|(prompt, id)| {
            let mut followup = Followup::new(id, prompt.text, prompt.attachments, prompt.anchor);
            followup.restored = Some(if followup.anchor.is_some() {
                Restored::Unchecked
            } else {
                Restored::Checked
            });
            followup
        });
        self.followups.splice(at..at, restored);
        let _ = self.present();
    }

    /// Lets go of the restored prompts `snapshot` shows already sent, or
    /// makes them this window's to send once it can show they are not, or
    /// never will. Called as they are about to go.
    pub(super) fn settle_restored_prompts(
        &mut self,
        target: Target,
        snapshot: &Snapshot,
    ) -> Settled {
        if !self
            .followups
            .iter()
            .any(|followup| followup.restored == Some(Restored::Unchecked))
        {
            self.restored_wait = None;
            return Settled::Unchanged;
        }
        let arrived = match self.restored_arrived(snapshot) {
            Some(arrived) => arrived,
            None => {
                let wait = self.restored_wait.get_or_insert_with(|| RestoredWait {
                    since: Instant::now(),
                    rechecking: false,
                });
                let waited = wait.since.elapsed();
                if waited < RESTORED_PATIENCE {
                    // The snapshot that brings the latest messages brings
                    // this back; this is for the one that never comes.
                    if std::mem::replace(&mut wait.rechecking, true) {
                        return Settled::Waiting(Task::none());
                    }
                    let left = RESTORED_PATIENCE - waited;
                    return Settled::Waiting(cosmic::task::future(async move {
                        tokio::time::sleep(left).await;
                        Message::ChatUi(Action::DispatchQueued(target))
                    }));
                }
                false
            }
        };
        self.restored_wait = None;
        if arrived {
            self.followups
                .retain(|followup| followup.restored != Some(Restored::Unchecked));
            let _ = self.present();
            return Settled::Dropped;
        }
        for followup in &mut self.followups {
            if followup.restored == Some(Restored::Unchecked) {
                followup.restored = Some(Restored::Checked);
            }
        }
        Settled::Unchanged
    }

    /// Whether `snapshot` shows the unchecked restored prompts already sent,
    /// as the one prompt they go as, after where each was held: none until
    /// it shows the conversation's latest messages.
    fn restored_arrived(&self, snapshot: &Snapshot) -> Option<bool> {
        let restored: Vec<&Followup> = self
            .followups
            .iter()
            .filter(|followup| followup.restored == Some(Restored::Unchecked))
            .collect();
        let mut anchors = Vec::with_capacity(restored.len());
        for followup in &restored {
            match &followup.anchor {
                Some(anchor) if anchor.matches_session(&self.session) => anchors.push(anchor),
                // Held in another conversation: nothing here can show it.
                _ => return Some(false),
            }
        }
        if snapshot.history_loading || snapshot.has_later {
            return None;
        }
        let items = &snapshot.items;
        let mut after = 0;
        for anchor in anchors {
            let Some(last) = &anchor.last_user else {
                continue;
            };
            let Some(index) = items
                .iter()
                .rposition(|item| user_message(item).is_some_and(|(id, _)| id == last.as_str()))
            else {
                // Out of view, or not recognizable: nothing in view can be
                // told apart as sent after it.
                return Some(false);
            };
            after = after.max(index + 1);
        }
        let (text, _) = combine_followups(restored.into_iter());
        let text = text.trim();
        if text.is_empty() {
            return Some(false);
        }
        let shown = (after..items.len()).any(|index| {
            user_message(&items[index]).is_some_and(|(_, message)| {
                holds_lines(message, text, complete_user_block(snapshot, index, message))
            })
        });
        Some(
            shown
                || snapshot
                    .queued_messages
                    .iter()
                    .any(|queued| holds_lines(&queued.text, text, queued.editable)),
        )
    }
}

/// Whether `message` has `part` as whole lines of it, as follow-ups sent
/// together are. A `message` that may not be `whole` cannot show that its
/// last line ends where `part` does.
fn holds_lines(message: &str, part: &str, whole: bool) -> bool {
    let message = message.trim();
    message.match_indices(part).any(|(at, _)| {
        let end = at + part.len();
        (at == 0 || message[..at].ends_with('\n'))
            && (end == message.len() && whole || message[end..].starts_with('\n'))
    })
}

#[cfg(test)]
mod tests {
    use super::holds_lines;

    #[test]
    fn prompts_sent_together_are_whole_lines_of_the_message() {
        assert!(holds_lines("first\nsecond", "first\nsecond", true));
        assert!(holds_lines(
            "earlier\nfirst\nsecond\nlater",
            "first\nsecond",
            true
        ));
        assert!(holds_lines("  first\nsecond\n", "first\nsecond", true));
        assert!(!holds_lines(
            "first\nsecond thoughts",
            "first\nsecond",
            true
        ));
        assert!(!holds_lines("the first\nsecond", "first\nsecond", true));
        assert!(!holds_lines("second\nfirst", "first\nsecond", true));
        assert!(
            !holds_lines("earlier\nfirst\nsecond", "first\nsecond", false),
            "a preview may stop partway through its last line"
        );
        assert!(holds_lines("first\nsecond\nmore", "first\nsecond", false));
    }
}
