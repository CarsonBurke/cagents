//! Prompts written to a conversation while a confirmed update held its new
//! turns, saved with the window to go once the conversation reopens.
//!
//! The window that sends them may close before its next save says so, and
//! the one after would then send them again. So each prompt is saved with
//! where the conversation stood when it was held: the reader's last message
//! in it then. A reopened window looks after that message, in the provider's
//! saved history, its own queue and what the conversation shows, for the
//! prompts as they are sent, together and in order. Finding them there, it
//! lets them go; finding the conversation without them, it sends them. Where
//! it cannot tell, sending them could deliver them twice and letting them go
//! could lose them, so they go back to the composer for the reader to decide.
//!
//! They were written before anything written in the reopened window, so
//! they are queued ahead of it, unless some of that is already on its way.
use super::*;
use crate::model::{HeldPromptAnchor, UpdateHeldPrompt};
use crate::update::held_prompt_history::{self, Delivery, Evidence};

/// How long restored prompts wait for the conversation's latest messages to
/// show before they go back to the composer: a conversation whose history
/// never loads, or one the reader keeps reading further back in, holds
/// nothing forever.
pub(super) const RESTORED_PATIENCE: Duration = Duration::from_secs(15);

/// Where a prompt an earlier window saved for an update stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Restored {
    /// An earlier window may have sent it before it closed, and this one
    /// has yet to look.
    Unchecked,
    /// This window's to send: the conversation does not have it.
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
    attachments: bool,
}

/// What the conversation in view says of the restored prompts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InView {
    Shows(Delivery),
    /// Its latest messages have yet to load, or the reader is further back.
    NotYet,
    /// Where the prompts were held is further back than what is loaded.
    Before,
}

/// What looking for restored prompts in the conversation came to.
pub(super) enum Settled {
    /// Nothing waits on the look: none needed one, or each is now this
    /// window's to send.
    Unchanged,
    /// A history read or the next provider publication settles the batch.
    Waiting(Task<Message>),
    /// None of them waits here any longer: the conversation already has
    /// them, or, where that can't be told, they are back in the composer.
    Gone,
}

impl Runtime {
    /// Where the conversation stands for a prompt held now, or none where
    /// nothing in view can show later whether it arrived: the conversation is
    /// hidden or its latest messages are out of view, or something of the reader's that
    /// may still arrive, which could read the same, is on its way.
    pub(super) fn held_prompt_anchor(&self) -> Option<HeldPromptAnchor> {
        if !self.commands.is_idle()
            || self.commands.outgoing().next().is_some()
            || !self.commands.unconfirmed().is_empty()
        {
            return None;
        }
        let snapshot = self.latest_transcript()?;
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
                followup.restored = Some(Restored::Unchecked);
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

    /// Lets go of the restored prompts already sent, makes those that were
    /// not this window's to send, and returns those it can't tell of to the
    /// composer. Called as they are about to go.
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
        let in_view = self.restored_in_view(snapshot);
        if in_view == InView::Shows(Delivery::Sent) {
            return self.finish_restored_prompts(Delivery::Sent);
        }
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
            let delivery = saved_delivery(
                session,
                batch.anchors.clone(),
                batch.text.clone(),
                batch.attachments,
            );
            return Settled::Waiting(cosmic::task::future(async move {
                Message::ChatUi(Action::RestoredPromptHistory(target, id, delivery.await))
            }));
        }
        if in_view == InView::NotYet {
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
        self.finish_restored_prompts(match in_view {
            InView::Shows(delivery) => delivery,
            InView::NotYet | InView::Before => Delivery::Unclear,
        })
    }

    /// The restored prompts as the one prompt they go as, and where they
    /// were held. Held and sent together, one held where the conversation's
    /// place could not be recorded was held no earlier than the rest.
    fn restored_batch(&self) -> HistoryBatch {
        let restored = self
            .followups
            .iter()
            .filter(|followup| followup.restored == Some(Restored::Unchecked));
        let (text, attachments) = combine_followups(restored.clone());
        HistoryBatch {
            ids: restored.clone().map(|followup| followup.id).collect(),
            anchors: restored
                .filter_map(|followup| followup.anchor.clone())
                .collect(),
            text: text.trim_matches('\n').to_owned(),
            attachments: !attachments.is_empty(),
        }
    }

    /// What to ask the provider's saved history, where it keeps one.
    fn restored_history_batch(&self) -> Option<HistoryBatch> {
        let batch = self.restored_batch();
        (self.session.launch.session_id.is_some()
            && held_prompt_history::supports(self.session.launch.provider, &batch.anchors))
        .then_some(batch)
    }

    /// Saved history settles the restored prompts, except where it can't say
    /// and the conversation's latest messages still may. Returns whether the
    /// prompts left the queue, for one that was waiting on the answer `id`.
    pub(super) fn accept_restored_history(
        &mut self,
        id: uuid::Uuid,
        saved: Delivery,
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
        let in_view = self.restored_in_view(&latest);
        let delivery = match (saved, in_view) {
            (Delivery::Sent, _) | (_, InView::Shows(Delivery::Sent)) => Delivery::Sent,
            // The conversation may show what its saved history has yet to.
            (_, InView::Shows(Delivery::Unclear | Delivery::Unknown)) | (Delivery::Unclear, _) => {
                Delivery::Unclear
            }
            (Delivery::NotSent, _) | (_, InView::Shows(Delivery::NotSent)) => Delivery::NotSent,
            (Delivery::Unknown, InView::Before) => Delivery::Unclear,
            (Delivery::Unknown, InView::NotYet) => {
                self.restored_wait = Some(RestoredWait::Publication {
                    since: Instant::now(),
                    rechecking: false,
                });
                return Some(false);
            }
        };
        let settled = self.finish_restored_prompts(delivery);
        if delivery == Delivery::Sent && in_view != InView::Shows(Delivery::Sent) {
            // Nothing in view says where they went.
            self.note_attempt(
                "What was held for the update had already been sent, so it wasn't sent again.",
            );
        }
        Some(matches!(settled, Settled::Gone))
    }

    fn finish_restored_prompts(&mut self, delivery: Delivery) -> Settled {
        self.restored_wait = None;
        match delivery {
            Delivery::Sent => {
                self.followups
                    .retain(|followup| followup.restored != Some(Restored::Unchecked));
            }
            Delivery::NotSent => {
                // Not sent before now, wherever the conversation stands.
                let now = self.held_prompt_anchor();
                for followup in &mut self.followups {
                    if followup.restored == Some(Restored::Unchecked) {
                        followup.restored = Some(Restored::Checked);
                        if now.is_some() {
                            followup.anchor.clone_from(&now);
                        }
                    }
                }
                return Settled::Unchanged;
            }
            Delivery::Unclear | Delivery::Unknown => self.return_restored_prompts(),
        }
        let _ = self.present();
        Settled::Gone
    }

    /// Returns the restored prompts to the composer, with everything written
    /// after them, which can't go ahead of them.
    fn return_restored_prompts(&mut self) {
        let Some(first) = self
            .followups
            .iter()
            .position(|followup| followup.restored == Some(Restored::Unchecked))
        else {
            return;
        };
        let returned = self.followups.split_off(first);
        let restored = returned
            .iter()
            .filter(|followup| followup.restored == Some(Restored::Unchecked))
            .count();
        let (text, attachments) = combine_followups(returned.iter());
        self.insert_recovered_queue(&text, attachments);
        self.restored_waiting = Some(
            RestoredWaiting {
                count: restored,
                whole: true,
                delivery: RecoveredDelivery::HeldForUpdate,
            }
            .including(self.restored_waiting),
        );
    }

    /// Whether an earlier window may have sent this held message, which this
    /// one is looking into.
    pub(super) fn checking_restored(&self, id: u64) -> bool {
        self.restored_wait.is_some()
            && self
                .followups
                .iter()
                .any(|followup| followup.id == id && followup.restored == Some(Restored::Unchecked))
    }

    /// What `snapshot` says of the unchecked restored prompts, as the one
    /// prompt they go as, after where each was held.
    fn restored_in_view(&self, snapshot: &Snapshot) -> InView {
        let batch = self.restored_batch();
        if !batch
            .anchors
            .iter()
            .all(|anchor| anchor.matches_session(&self.session))
        {
            // Held in another conversation: nothing here can show it.
            return InView::Shows(Delivery::Unclear);
        }
        let anchored = !batch.anchors.is_empty();
        let mut evidence = Evidence::new(&batch.text, batch.attachments);
        let shown = self.latest_transcript();
        for queued in &shown.as_deref().unwrap_or(snapshot).queued_messages {
            evidence.input(&queued.text, queued.editable);
        }
        if evidence.delivery(anchored) == Delivery::Sent {
            return InView::Shows(Delivery::Sent);
        }
        let Some(snapshot) = shown.filter(|shown| !shown.history_loading && !shown.has_later)
        else {
            return InView::NotYet;
        };
        let items = &snapshot.items;
        let mut after = 0;
        for last in batch.anchors.iter().map(|anchor| &anchor.last_user) {
            let found = match last {
                Some(last) => items.iter().rposition(|item| {
                    user_message(item).is_some_and(|(id, _)| id == last.as_str())
                }),
                // Held where the conversation began.
                None if snapshot.has_earlier => None,
                None => continue,
            };
            let Some(index) = found else {
                return InView::Before;
            };
            after = after.max(index + 1);
        }
        if !anchored && snapshot.has_earlier {
            return InView::Before;
        }
        for (index, item) in items.iter().enumerate().skip(after) {
            match user_message(item) {
                Some((_, message)) => {
                    evidence.input(message, complete_user_block(&snapshot, index, message));
                }
                None if item.role == chat::Role::User => evidence.input("", true),
                None => {}
            }
        }
        InView::Shows(evidence.delivery(anchored))
    }
}

/// Whether the provider's saved history for `session` has `text`, sent after
/// each of `anchors`. A device window asks the device, whose history it is.
pub(super) async fn saved_delivery(
    session: chat::Session,
    anchors: Vec<HeldPromptAnchor>,
    text: String,
    attachments: bool,
) -> Delivery {
    let remote = crate::device::is_remote();
    tokio::task::spawn_blocking(move || {
        if !remote {
            return held_prompt_history::delivery(&session, &anchors, &text, attachments);
        }
        cagents_conversation_history::remote::held_prompt_delivery(
            session,
            anchors,
            text,
            attachments,
        )
        .inspect_err(|error| {
            tracing::warn!(%error, "the device couldn't say whether messages were sent");
        })
        .unwrap_or(Delivery::Unknown)
    })
    .await
    .unwrap_or(Delivery::Unknown)
}

#[cfg(test)]
mod tests {
    use crate::update::held_prompt_history::holds_lines;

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
