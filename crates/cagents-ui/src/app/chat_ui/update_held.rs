//! Prompts waiting here for their conversation's next turn, saved with the
//! window so that closing, quitting, updating and restarting keep the queue:
//! those a confirmed update held, those behind a turn that still ran, and
//! those waiting for usage. They wait here again once the window is back,
//! for the same reason, and go as they would have gone. Those a stop left to
//! the reader still wait for the reader.
//!
//! The window that sends them may close before its next save says so, and
//! the one after would then send them again. So each prompt is saved with
//! where the conversation stood when it was held: the reader's last message
//! in it then. A reopened window looks after that message, and in the
//! provider's own queue, for the prompts as they are sent, together and in
//! order, but a command by itself; finding them there, it lets them go. Where
//! the same words are there and may be these, they wait for the reader. Where
//! nothing tells, they go only if the window that saved them knew them unsent:
//! one that sends them saves that they are gone first.
//!
//! They were written before anything written in the reopened window, so
//! they are queued ahead of it, unless some of that is already on its way.
use super::*;
use crate::model::{HeldFor, HeldPromptAnchor, UpdateHeldPrompt};
use crate::update::held_prompt_history::{self, Look, holds_lines};

/// How long restored prompts wait for the conversation's latest messages to
/// show before they are left to the reader: a conversation whose history
/// never loads, or one the reader keeps reading further back in, may have
/// them, and says so to nobody.
pub(super) const RESTORED_PATIENCE: Duration = Duration::from_secs(15);

/// Where a prompt an earlier window saved stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Restored {
    /// An earlier window may have sent it before it closed, and this one
    /// has yet to look.
    Unchecked,
    /// This window's to send: the conversation does not have it.
    Checked,
    /// The conversation may have it, so it stays until the reader sends or
    /// removes it.
    Doubtful,
}

/// What a conversation shows of the restored prompts yet to be looked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arrival {
    Arrived,
    Missing,
    /// They may be there: the same words are, or something is that could be
    /// these files, and nothing tells it apart.
    Unclear,
    /// Neither they nor the like are in view, and more is out of view.
    Untold,
    /// Its latest messages are yet to show.
    NotShown,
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
    /// Where each was held, or none where that isn't known for all of them:
    /// the same words anywhere in the conversation may then be these.
    anchors: Vec<HeldPromptAnchor>,
    placed: bool,
    text: String,
}

/// What looking for restored prompts in the conversation came to.
pub(super) enum Settled {
    /// Nothing waits on the look: none needed one, or each is now this
    /// window's to send, or the reader's.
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
        // The saved conversation on the page goes on from where a connection
        // that ended left it. Only the chat's own connection can show that
        // nothing was said yet, and only while it has the messages: one out
        // of sight can have let go of them.
        let own = (self.handle()).and_then(|own| own.resident_snapshot_with_clock());
        let (snapshot, whole) = match own {
            _ if self.reads_saved_view() => (self.snapshot.clone(), false),
            Some((own, _)) => (own, true),
            None => (self.latest_snapshot(), false),
        };
        if snapshot.history_loading || snapshot.has_later || !snapshot.queued_messages.is_empty() {
            return None;
        }
        let last_user = match user_messages(&snapshot).next_back() {
            Some((id, _)) => Some(id.to_owned()),
            None if whole && !snapshot.has_earlier => None,
            None => return None,
        };
        HeldPromptAnchor::new(&self.session, last_user)
    }

    /// The held follow-ups saved to wait here again once the conversation
    /// reopens, in the order they were written, each with what it waits for:
    /// the update that `holds` its turns, the next turn, or the reader.
    ///
    /// Each is saved with where the conversation stands now, which is
    /// after anything that could read the same before it was held, or with no
    /// place where that cannot be told now: where it stood earlier may have a
    /// message reading the same since. One an earlier window may have sent,
    /// as this one has yet to look for it or could not tell, keeps what it
    /// came with.
    ///
    /// Those the daemon was given are saved as a message not confirmed, which
    /// never sends on its own.
    pub(super) fn update_held_prompts(&self, holds: bool) -> Vec<UpdateHeldPrompt> {
        let mut now = None;
        let mut held = Vec::new();
        for followup in &self.followups {
            if !self.held_on_leaving(followup, holds) {
                continue;
            }
            let (anchor, unsent) = match followup.restored {
                Some(Restored::Unchecked) => (followup.anchor.clone(), followup.unsent),
                Some(Restored::Doubtful) => (followup.anchor.clone(), false),
                // Still held here, and so not yet sent from here.
                Some(Restored::Checked) | None => (
                    now.get_or_insert_with(|| self.held_prompt_anchor()).clone(),
                    true,
                ),
            };
            held.push(UpdateHeldPrompt {
                text: followup.text.clone(),
                attachments: followup.attachments.clone(),
                anchor,
                held_for: if followup.restored == Some(Restored::Doubtful) {
                    HeldFor::Check
                } else if self.followups_stopped || !self.held_choices.is_empty() {
                    // A release that doesn't know of the setting held for them
                    // would send them under another by themselves.
                    HeldFor::Reader
                } else if holds || followup.held_for_update {
                    HeldFor::Update
                } else {
                    HeldFor::Turn
                },
                unsent,
            });
        }
        held
    }

    /// Takes what is held here for the runtime this conversation reopens in,
    /// as the next window would get it. What is on its way stays.
    pub(super) fn take_held_prompts(&mut self) -> Vec<UpdateHeldPrompt> {
        let held = self.update_held_prompts(false);
        let mut followups = std::mem::take(&mut self.followups);
        followups.retain(|followup| !self.held_on_leaving(followup, false));
        self.followups = followups;
        held
    }

    fn held_on_leaving(&self, followup: &Followup, holds: bool) -> bool {
        self.saved_as_held(followup, holds)
            && !self
                .commands
                .followup_left_unconfirmed(followup.id, commands::Leaving::Window)
    }

    /// Whether [`Self::update_held_prompts`] saves `followup`, rather than
    /// the draft. An update's own message to resume work is held only by an
    /// update: a later window can't tell whether the work still needs it. A
    /// conversation yet to start has nothing to hold it in. One already going
    /// that nothing else saves may have arrived, so it never goes by itself.
    fn saved_as_held(&self, followup: &Followup, holds: bool) -> bool {
        !self.commands.sends_followup(followup.id)
            && ((holds && !self.followups_stopped)
                || followup.restored.is_some()
                || (!followup.resumes_work && !self.session.is_unstarted()))
    }

    /// [`Self::persistent_draft`] without the follow-ups
    /// [`Self::update_held_prompts`] saves.
    pub(super) fn persistent_draft_without_update_held(
        &self,
        holds: bool,
    ) -> (String, Vec<Attachment>) {
        self.unsent_with(
            self.queued.as_ref(),
            commands::Leaving::Window,
            |followup| !self.saved_as_held(followup, holds),
        )
    }

    /// Queues prompts an earlier window saved.
    ///
    /// They were written before anything written in this window, so they
    /// take their place after the update's message to resume stopped work
    /// and any saved before them, ahead of the rest.
    ///
    /// The queue goes as one prompt, so one a stop left to the reader keeps it
    /// all. One the conversation may have stays by itself.
    pub(super) fn hold_update_prompts(&mut self, held: Vec<UpdateHeldPrompt>) {
        self.followups_stopped |= held.iter().any(|prompt| prompt.held_for == HeldFor::Reader);
        let at = self
            .written_earlier_at(|followup| followup.restored.is_some() || followup.resumes_work);
        let restored = held
            .into_iter()
            .map(|prompt| {
                let mut followup = Followup::new(0, prompt.text, prompt.attachments, prompt.anchor);
                followup.restored = Some(if prompt.held_for == HeldFor::Check {
                    Restored::Doubtful
                } else {
                    Restored::Unchecked
                });
                followup.unsent = prompt.unsent;
                followup.held_for_update = prompt.held_for == HeldFor::Update;
                followup
            })
            .collect();
        self.insert_written_earlier(at, restored);
        self.note_doubtful();
        let _ = self.present();
    }

    /// Says at the composer that the conversation may have some of what is
    /// held.
    fn note_doubtful(&mut self) {
        let doubtful = self.followups.len() - self.going_followups().count();
        if doubtful == 0 {
            return;
        }
        let ids = self.followups.iter().map(|followup| followup.id).collect();
        self.note_standing(
            composer_note::Standing::Held(ids),
            if doubtful == 1 {
                "Your waiting message may already be in this chat. Check before you send it."
            } else {
                "Your waiting messages may already be in this chat. Check before you send them."
            },
        );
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

    /// Whether an idle conversation's queue stands still only until it is
    /// known whether the prompts an update held were already sent.
    pub(super) fn checks_restored_prompts(&self) -> bool {
        self.restored_wait.is_some()
            && !self.snapshot.busy
            && !self.disconnected
            && !self.provider_stopped()
            && self
                .followups
                .iter()
                .any(|followup| followup.restored == Some(Restored::Unchecked))
    }

    /// Lets go of the restored prompts `snapshot` shows already sent, or
    /// makes them this window's to send once it can show they are not, or
    /// never will. Called as they are about to go.
    pub(super) fn settle_restored_prompts(
        &mut self,
        target: Target,
        snapshot: &Snapshot,
    ) -> Settled {
        if self.next_unchecked(snapshot).is_empty() {
            self.restored_wait = None;
            return Settled::Unchanged;
        }
        let arrival = self.restored_arrival(snapshot);
        if arrival == Arrival::Arrived {
            return self.finish_restored_prompts(arrival, snapshot);
        }
        // A device window asks the device, whose history it is; one that
        // couldn't say waits for the conversation to show them instead.
        let remote = crate::device::is_remote();
        if !matches!(self.restored_wait, Some(RestoredWait::Publication { .. }))
            && let Some(batch) = self.restored_history_batch(snapshot)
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
                let look = tokio::task::spawn_blocking(move || {
                    if remote {
                        cagents_conversation_history::remote::delivered(
                            session,
                            batch.anchors.clone(),
                            batch.text.clone(),
                        )
                        // It says only whether it found them.
                        .map(|delivered| {
                            if delivered {
                                Look::Delivered
                            } else {
                                Look::Unknown
                            }
                        })
                        .inspect_err(|error| {
                            tracing::warn!(%error, "the device couldn't say whether held messages were sent");
                        })
                        .unwrap_or(Look::Unknown)
                    } else {
                        held_prompt_history::look(&session, &batch.anchors, &batch.text)
                    }
                })
                .await
                .unwrap_or(Look::Unknown);
                Message::ChatUi(Action::RestoredPromptHistory(target, id, look))
            }));
        }
        if arrival == Arrival::NotShown {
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
        self.finish_restored_prompts(arrival, snapshot)
    }

    /// The restored prompts yet to be looked for that go next, as one prompt.
    /// Those after them are looked for once these went.
    fn next_unchecked(&self, snapshot: &Snapshot) -> Vec<&Followup> {
        let mut next = self.next_followups(snapshot);
        next.retain(|followup| followup.restored == Some(Restored::Unchecked));
        next
    }

    /// What to look for in the saved conversation, where `snapshot` leaves
    /// something to look for: prompts held at a place unknown here may be
    /// anywhere in it, which only a view of the whole of it rules out.
    fn restored_history_batch(&self, snapshot: &Snapshot) -> Option<HistoryBatch> {
        let restored = self.next_unchecked(snapshot);
        let anchors = restored
            .iter()
            .map(|followup| {
                followup
                    .anchor
                    .clone()
                    .filter(|anchor| anchor.matches_session(&self.session))
            })
            .collect::<Option<Vec<_>>>();
        let placed = anchors.is_some();
        let whole = !snapshot.history_loading && !snapshot.has_later && !snapshot.has_earlier;
        let anchors = anchors.unwrap_or_default();
        if (!placed && whole)
            || !held_prompt_history::supports(self.session.launch.provider, &anchors)
        {
            return None;
        }
        let (text, attachments) = combine_followups(restored.iter().copied());
        let text = text.trim_matches('\n').to_owned();
        if text.is_empty() || !attachments.is_empty() {
            return None;
        }
        Some(HistoryBatch {
            ids: restored.iter().map(|followup| followup.id).collect(),
            anchors,
            placed,
            text,
        })
    }

    /// Saved history can prove delivery, or that they are not there, or show
    /// the same words where these may have gone. An inconclusive read leaves the prompts held until the
    /// latest provider messages can settle them.
    /// Returns whether the prompts were let go.
    pub(super) fn accept_restored_history(&mut self, id: uuid::Uuid, look: Look) -> Option<bool> {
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
                .restored_history_batch(&latest)
                .is_some_and(|batch| batch == *wait.batch);
        let placed = wait.batch.placed;
        self.restored_wait = None;
        if !matches {
            return Some(false);
        }
        let arrival = match (look, placed) {
            (Look::Delivered, true) => Arrival::Arrived,
            (Look::Delivered, false) => Arrival::Unclear,
            (Look::Unknown, _) => self.restored_arrival(&latest),
            // What the provider holds, or says since, isn't in there yet.
            (Look::Missing, _) => match self.restored_arrival(&latest) {
                shown @ (Arrival::Arrived | Arrival::Unclear) => shown,
                Arrival::Missing | Arrival::Untold | Arrival::NotShown => Arrival::Missing,
            },
        };
        match arrival {
            Arrival::Arrived | Arrival::Missing | Arrival::Unclear | Arrival::Untold => {
                self.finish_restored_prompts(arrival, &latest);
                Some(arrival == Arrival::Arrived)
            }
            Arrival::NotShown => {
                self.restored_wait = Some(RestoredWait::Publication {
                    since: Instant::now(),
                    rechecking: false,
                });
                Some(false)
            }
        }
    }

    /// Settles the prompts looked for in `snapshot`. Prompts go in order, so
    /// where these didn't, neither did those after them, and where that isn't
    /// known the reader decides on all.
    fn finish_restored_prompts(&mut self, arrival: Arrival, snapshot: &Snapshot) -> Settled {
        self.restored_wait = None;
        let next = self.next_unchecked(snapshot);
        if arrival == Arrival::Arrived {
            let ids: Vec<u64> = next.iter().map(|followup| followup.id).collect();
            self.followups
                .retain(|followup| !ids.contains(&followup.id));
            let _ = self.present();
            return Settled::Dropped;
        }
        // A provider's history can leave out a command it ran.
        let command = next
            .first()
            .is_some_and(|followup| is_command(&followup.text, snapshot));
        let missing = match arrival {
            Arrival::Missing if !command => true,
            Arrival::Missing | Arrival::Untold | Arrival::NotShown => self
                .followups
                .iter()
                .filter(|followup| followup.restored == Some(Restored::Unchecked))
                .all(|followup| followup.unsent),
            Arrival::Arrived | Arrival::Unclear => false,
        };
        for followup in &mut self.followups {
            if followup.restored == Some(Restored::Unchecked) {
                followup.restored = Some(if missing {
                    Restored::Checked
                } else {
                    Restored::Doubtful
                });
            }
        }
        self.note_doubtful();
        Settled::Unchanged
    }

    /// Whether `snapshot` shows the unchecked restored prompts that go next
    /// already sent, as the one prompt they go as, after where each was held.
    fn restored_arrival(&self, snapshot: &Snapshot) -> Arrival {
        let restored = self.next_unchecked(snapshot);
        let (text, attachments) = combine_followups(restored.iter().copied());
        let text = text.trim_matches('\n');
        // Held in this conversation, at a place that was known.
        let placed = restored.iter().all(|followup| {
            followup
                .anchor
                .as_ref()
                .is_some_and(|anchor| anchor.matches_conversation(&self.session))
        });
        if snapshot
            .queued_messages
            .iter()
            .any(|queued| !text.is_empty() && holds_lines(&queued.text, text, queued.editable))
        {
            // The queue was empty when those with a place were held. Files
            // don't show there to tell them by.
            return if placed && attachments.is_empty() {
                Arrival::Arrived
            } else {
                Arrival::Unclear
            };
        }
        if text.is_empty() && !snapshot.queued_messages.is_empty() {
            // Files alone have no words to tell them by there.
            return Arrival::Unclear;
        }
        if snapshot.history_loading || snapshot.has_later {
            return Arrival::NotShown;
        }
        let items = &snapshot.items;
        // Past the last message each was held behind, or none where one was
        // held in a place not known, out of view, or not recognizable.
        let after = placed
            .then(|| {
                restored.iter().try_fold(0_usize, |after, followup| {
                    let Some(last) = &followup.anchor.as_ref()?.last_user else {
                        return Some(after);
                    };
                    items
                        .iter()
                        .rposition(|item| {
                            user_message(item).is_some_and(|(id, _)| id == last.as_str())
                        })
                        .map(|index| after.max(index + 1))
                })
            })
            .flatten();
        let said: Vec<_> = (after.unwrap_or_default()..items.len())
            .filter_map(|index| user_message(&items[index]).map(|(_, message)| (index, message)))
            .collect();
        let shown = !text.is_empty()
            && said.iter().any(|&(index, message)| {
                holds_lines(message, text, complete_user_block(snapshot, index, message))
            });
        if shown {
            return if after.is_some() && attachments.is_empty() {
                Arrival::Arrived
            } else {
                Arrival::Unclear
            };
        }
        if text.is_empty() && self.shows_user_file(items, after.unwrap_or_default()) {
            // Another path can lead to the same file, so any file of the
            // person's since then may be these.
            return Arrival::Unclear;
        }
        // A message in view only in part may go on with these words, and how
        // a conversation shows a message's files is its provider's own.
        let hidden = said.iter().any(|&(index, message)| {
            !attachments.is_empty() || !complete_user_block(snapshot, index, message)
        });
        if hidden || after.is_none() && snapshot.has_earlier {
            Arrival::Untold
        } else {
            Arrival::Missing
        }
    }

    /// Whether the person's messages from `items[after]` on have a file. Those
    /// of the message just before belong to that one: its words and its files
    /// are items of their own.
    fn shows_user_file(&self, items: &[Arc<chat::Item>], after: usize) -> bool {
        let provider = self.session.launch.provider;
        let before = after
            .checked_sub(1)
            .and_then(|index| message_key(provider, &items[index].id));
        items[after..].iter().any(|item| {
            item.role == chat::Role::User
                && matches!(item.content, ItemContent::Image { .. })
                && (before.is_none() || message_key(provider, &item.id) != before)
        })
    }
}

impl Cagents {
    /// Puts the prompts an earlier window saved for `card` at the start of
    /// its draft, for a chat that has no turn for them to wait for.
    pub(super) fn draft_saved_queue(&mut self, card: CardId) {
        let Some(held) = self.chat_ui.held_for_update.remove(&card) else {
            return;
        };
        let draft = self.chat_ui.drafts.entry(card).or_default();
        *draft = held
            .iter()
            .map(|prompt| prompt.text.as_str())
            .chain(std::iter::once(draft.as_str()))
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        for attachment in held.into_iter().flat_map(|prompt| prompt.attachments) {
            let attachments = self.chat_ui.draft_attachments.entry(card).or_default();
            if !attachments.contains(&attachment) {
                attachments.push(attachment);
            }
        }
        // A message there that may have been sent no longer leads it.
        if let Some(after) = self.chat_ui.sending_on_close.get_mut(&card) {
            *after = SentAfter::Unseen;
        }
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
