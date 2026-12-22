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
use crate::update::held_prompt_history::{self, holds_lines};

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

pub(super) enum RestoredWait {
    Publication { since: Instant, rechecking: bool },
    History(HistoryWait),
}

pub(super) struct HistoryWait {
    id: uuid::Uuid,
    turn: u64,
    launch: chat::Launch,
    batch: Arc<HistoryBatch>,
}

#[derive(PartialEq, Eq)]
struct HistoryBatch {
    ids: Vec<u64>,
    anchors: Vec<HeldPromptAnchor>,
    text: String,
}

/// What looking for restored prompts in the conversation came to.
pub(super) enum Settled {
    /// Nothing waits on the look: none needed one, or each is now this
    /// window's to send.
    Unchanged,
    /// A history read or the next provider publication settles the batch.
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
    /// they are sent.
    ///
    /// Each is saved with where the conversation stands now, which is
    /// after anything that could read the same before it was held, unless
    /// that cannot be told now, or an earlier window may have sent it: one
    /// this window has yet to look for keeps the anchor it came with.
    pub(super) fn update_held_prompts(&self, holds: bool) -> Vec<UpdateHeldPrompt> {
        let mut now = None;
        let mut held = Vec::new();
        for followup in &self.followups {
            if !holds && followup.restored.is_none() {
                continue;
            }
            let anchor = if followup.restored == Some(Restored::Unchecked) {
                followup.anchor.clone()
            } else {
                // Still held here, and so not yet sent from here.
                now.get_or_insert_with(|| self.held_prompt_anchor())
                    .clone()
                    .or_else(|| followup.anchor.clone())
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
    /// take their place after the update's message to resume stopped work
    /// and any saved before them, ahead of the rest.
    pub(super) fn hold_update_prompts(&mut self, held: Vec<UpdateHeldPrompt>) {
        let at = self
            .written_earlier_at(|followup| followup.restored.is_some() || followup.resumes_work);
        let restored = held
            .into_iter()
            .map(|prompt| {
                let mut followup = Followup::new(0, prompt.text, prompt.attachments, prompt.anchor);
                followup.restored = Some(if followup.anchor.is_some() {
                    Restored::Unchecked
                } else {
                    Restored::Checked
                });
                followup
            })
            .collect();
        self.insert_written_earlier(at, restored);
        let _ = self.present();
    }

    /// Queues the update's message to resume stopped work, which it wrote
    /// before anything held after it: ahead of all but another such message.
    pub(super) fn hold_update_resume(&mut self, held: HeldUpdateResume) {
        let at = self.written_earlier_at(|followup| followup.resumes_work);
        let mut followup = Followup::new(0, held.text, Vec::new(), self.held_prompt_anchor());
        followup.resumes_work = true;
        let id = self.insert_written_earlier(at, vec![followup]);
        if let Some(point) = held.point {
            self.resume_guards.push(ResumeGuard {
                id,
                point,
                checked: None,
            });
        }
        let _ = self.present();
    }

    /// Where follow-ups written before this window belong among those held:
    /// after the leading ones that were written earlier still, as `earlier`
    /// tells, and ahead of the rest. Once anything here is on its way they
    /// can no longer go ahead of it, and follow everything held.
    fn written_earlier_at(&self, earlier: impl Fn(&Followup) -> bool) -> usize {
        let on_its_way = !self.commands.is_idle()
            || self.commands.outgoing().next().is_some()
            || !self.commands.unconfirmed().is_empty();
        if on_its_way {
            return self.followups.len();
        }
        self.followups
            .iter()
            .position(|followup| !earlier(followup))
            .unwrap_or(self.followups.len())
    }

    /// Puts `followups` at `at` among those held, numbered in the order
    /// written: those after make room, with whatever names them by ID. Only
    /// held follow-ups carry IDs here, as nothing is on its way unless `at`
    /// is the end. The first one's ID.
    fn insert_written_earlier(&mut self, at: usize, mut followups: Vec<Followup>) -> u64 {
        let count = followups.len() as u64;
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
        for (followup, id) in followups.iter_mut().zip(first..) {
            followup.id = id;
        }
        self.followups.splice(at..at, followups);
        first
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
        let arrived = self.restored_arrived(snapshot);
        if arrived == Some(true) {
            return self.finish_restored_prompts(Some(snapshot));
        }
        // A device window asks the device, whose history it is; one that
        // couldn't say waits for the conversation to show them instead.
        let remote = crate::device::is_remote();
        if !matches!(self.restored_wait, Some(RestoredWait::Publication { .. }))
            && let Some(batch) = self.restored_history_batch()
        {
            if matches!(&self.restored_wait, Some(RestoredWait::History(_))) {
                return Settled::Waiting(Task::none());
            }
            let id = uuid::Uuid::new_v4();
            let batch = Arc::new(batch);
            self.restored_wait = Some(RestoredWait::History(HistoryWait {
                id,
                turn: snapshot.turn_generation,
                launch: self.session.launch.clone(),
                batch: batch.clone(),
            }));
            let session = self.session.clone();
            return Settled::Waiting(cosmic::task::future(async move {
                let delivered = tokio::task::spawn_blocking(move || {
                    if remote {
                        cagents_conversation_history::remote::delivered(
                            session,
                            batch.anchors.clone(),
                            batch.text.clone(),
                        )
                        .inspect_err(|error| {
                            tracing::warn!(%error, "the device couldn't say whether held messages were sent");
                        })
                        .unwrap_or(false)
                    } else {
                        held_prompt_history::delivered(
                            &session,
                            &batch.anchors,
                            &batch.text,
                        )
                    }
                })
                .await
                .unwrap_or(false);
                Message::ChatUi(Action::RestoredPromptHistory(target, id, delivered))
            }));
        }
        if arrived.is_none() {
            if !matches!(self.restored_wait, Some(RestoredWait::Publication { .. })) {
                self.restored_wait = Some(RestoredWait::Publication {
                    since: Instant::now(),
                    rechecking: false,
                });
            }
            if let Some(RestoredWait::Publication { since, rechecking }) = &mut self.restored_wait
                && let Some(left) = RESTORED_PATIENCE.checked_sub(since.elapsed())
            {
                if std::mem::replace(rechecking, true) {
                    return Settled::Waiting(Task::none());
                }
                return Settled::Waiting(cosmic::task::future(async move {
                    tokio::time::sleep(left).await;
                    Message::ChatUi(Action::DispatchQueued(target))
                }));
            }
        }
        self.finish_restored_prompts(None)
    }

    fn restored_history_batch(&self) -> Option<HistoryBatch> {
        let restored = self
            .followups
            .iter()
            .filter(|followup| followup.restored == Some(Restored::Unchecked));
        let anchors = restored
            .clone()
            .map(|followup| followup.anchor.clone())
            .collect::<Option<Vec<_>>>()?;
        if anchors.is_empty()
            || !held_prompt_history::supports(self.session.launch.provider, &anchors)
        {
            return None;
        }
        let (text, attachments) = combine_followups(restored.clone());
        let text = text.trim_matches('\n').to_owned();
        if text.is_empty() || !attachments.is_empty() {
            return None;
        }
        Some(HistoryBatch {
            ids: restored.map(|followup| followup.id).collect(),
            anchors,
            text,
        })
    }

    /// Saved history can prove delivery. An inconclusive read leaves the
    /// prompts held until the latest provider messages can settle them.
    /// Returns whether the prompts were let go.
    pub(super) fn accept_restored_history(
        &mut self,
        id: uuid::Uuid,
        delivered: bool,
    ) -> Option<bool> {
        let Some(RestoredWait::History(wait)) = self.restored_wait.as_ref() else {
            return None;
        };
        if wait.id != id {
            return None;
        }
        let latest = self.handle().map(|handle| handle.snapshot())?;
        let matches = latest.ready
            && !latest.busy
            && !latest.exited
            && latest.turn_generation == wait.turn
            && self.session.launch == wait.launch
            && self
                .restored_history_batch()
                .is_some_and(|batch| batch == *wait.batch);
        self.restored_wait = None;
        if !matches {
            return Some(false);
        }
        let arrived = if delivered {
            Some(true)
        } else {
            self.restored_arrived(&latest)
        };
        match arrived {
            Some(true) => {
                self.finish_restored_prompts(Some(&latest));
                Some(true)
            }
            Some(false) => {
                self.finish_restored_prompts(None);
                Some(false)
            }
            None => {
                self.restored_wait = Some(RestoredWait::Publication {
                    since: Instant::now(),
                    rechecking: false,
                });
                Some(false)
            }
        }
    }

    /// Lets go of the unchecked restored prompts if `arrived`, a snapshot of
    /// the conversation that has them, and otherwise holds them to be sent.
    fn finish_restored_prompts(&mut self, arrived: Option<&Snapshot>) -> Settled {
        self.restored_wait = None;
        if let Some(snapshot) = arrived {
            for followup in &self.followups {
                // One that waits with the provider can still be taken back.
                let waits = snapshot.queued_messages.iter().any(|queued| {
                    holds_lines(
                        &queued.text,
                        followup.text.trim_matches('\n'),
                        queued.editable,
                    )
                });
                if followup.restored == Some(Restored::Unchecked) && !waits {
                    self.commands.note_delivered(&followup.text);
                }
            }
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
        let (text, attachments) = combine_followups(restored.into_iter());
        let text = text.trim_matches('\n');
        if text.is_empty() || !attachments.is_empty() {
            return Some(false);
        }
        if snapshot
            .queued_messages
            .iter()
            .any(|queued| holds_lines(&queued.text, text, queued.editable))
        {
            return Some(true);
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
        Some((after..items.len()).any(|index| {
            user_message(&items[index]).is_some_and(|(_, message)| {
                holds_lines(message, text, complete_user_block(snapshot, index, message))
            })
        }))
    }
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
        assert!(holds_lines("first\nsecond\n", "first\nsecond", true));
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
        assert!(
            holds_lines("ab\nab\na", "ab\na", true),
            "past a false start"
        );
        assert!(holds_lines(
            "earlier\n  indented\nnext",
            "  indented\nnext",
            true
        ));
    }
}
