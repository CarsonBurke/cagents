//! Which prompts the reviewer is deciding, and which it is done with. Pure
//! bookkeeping: the service feeds it what the sessions show and acts on what
//! it returns, so the races it settles are tested here without a provider.

use std::collections::BTreeMap;

use crate::{
    chat,
    model::{AgentId, RunId, TerminalId},
    permission_review::{ANSWER_WINDOW_MS, MAX_PROMPTS_PER_TURN},
};

/// A prompt, by the session it stopped and its provider's request ID.
pub(super) type Key = (TerminalId, String);

/// A turn starts only for prompts with at least this long left to answer.
pub(super) const LEAST_TIME_TO_DECIDE_MS: u64 = 20_000;

#[derive(Debug, Clone)]
struct Tracked {
    request: chat::Request,
    seen_ms: u64,
    reviewing: bool,
}

/// One reviewer turn deciding some prompts.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Turn {
    pub(super) run: RunId,
    pub(super) agent: AgentId,
    /// Each prompt with how the reviewer's reply names it, as it was when
    /// the turn started.
    pub(super) prompts: Vec<(String, Key, chat::Request)>,
}

/// Whether the reviewer may still answer a prompt it was asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Claim {
    /// It still waits, unchanged, on this turn's answer.
    Current,
    /// The person, or the provider, settled or replaced it first.
    Gone,
    /// Its time ran out and it was left for the person.
    Expired,
}

#[derive(Debug, Default)]
pub(super) struct Ledger {
    prompts: BTreeMap<Key, Tracked>,
    /// Prompts the reviewer is done with that still wait for the person. It
    /// never takes one up again, so whatever it left stays the person's.
    settled: BTreeMap<Key, chat::Request>,
    turn: Option<Turn>,
}

impl Ledger {
    /// Takes in every prompt the reviewed sessions wait on now. A prompt no
    /// longer among them was answered, by the person or the provider, and is
    /// forgotten; one seen for the first time starts its answer window.
    /// Returns the prompts whose window just closed, which are left for the
    /// person.
    pub(super) fn observe(
        &mut self,
        pending: impl IntoIterator<Item = (TerminalId, chat::Request)>,
        now_ms: u64,
    ) -> Vec<(Key, chat::Request)> {
        let pending: BTreeMap<Key, chat::Request> = pending
            .into_iter()
            .map(|(session, request)| ((session, request.id.clone()), request))
            .collect();
        // A provider may reuse an ID for a later request, as a restarted
        // adapter can; that is a new prompt.
        self.settled
            .retain(|key, request| pending.get(key) == Some(request));
        self.prompts
            .retain(|key, tracked| pending.get(key) == Some(&tracked.request));
        for (key, request) in pending {
            if !self.settled.contains_key(&key) && !self.prompts.contains_key(&key) {
                self.prompts.insert(
                    key,
                    Tracked {
                        request,
                        seen_ms: now_ms,
                        reviewing: false,
                    },
                );
            }
        }
        let expired: Vec<Key> = self
            .prompts
            .iter()
            .filter(|(_, tracked)| now_ms.saturating_sub(tracked.seen_ms) >= ANSWER_WINDOW_MS)
            .map(|(key, _)| key.clone())
            .collect();
        expired
            .into_iter()
            .map(|key| {
                let request = self.prompts.remove(&key).expect("listed above").request;
                self.settled.insert(key.clone(), request.clone());
                (key, request)
            })
            .collect()
    }

    /// The prompts a new turn should decide, oldest first: those not being
    /// decided already with enough of their window left.
    pub(super) fn due(&self, now_ms: u64) -> Vec<(Key, chat::Request)> {
        let mut due: Vec<_> = self
            .prompts
            .iter()
            .filter(|(_, tracked)| {
                !tracked.reviewing
                    && (tracked.seen_ms + ANSWER_WINDOW_MS).saturating_sub(now_ms)
                        >= LEAST_TIME_TO_DECIDE_MS
            })
            .collect();
        due.sort_by_key(|(key, tracked)| (tracked.seen_ms, (*key).clone()));
        due.into_iter()
            .take(MAX_PROMPTS_PER_TURN)
            .map(|(key, tracked)| (key.clone(), tracked.request.clone()))
            .collect()
    }

    pub(super) fn turn(&self) -> Option<&Turn> {
        self.turn.as_ref()
    }

    /// Records that `turn` now decides its prompts.
    pub(super) fn begin(&mut self, turn: Turn) {
        debug_assert!(self.turn.is_none(), "one turn at a time");
        for (_, key, _) in &turn.prompts {
            if let Some(tracked) = self.prompts.get_mut(key) {
                tracked.reviewing = true;
            }
        }
        self.turn = Some(turn);
    }

    /// Ends the current turn. Its prompts not yet claimed stay with it until
    /// [`Ledger::claim`] or their window closes; none is decided twice.
    pub(super) fn end_turn(&mut self) -> Option<Turn> {
        self.turn.take()
    }

    /// Whether any prompt the current turn decides can still be answered.
    pub(super) fn turn_is_live(&self) -> bool {
        self.turn.as_ref().is_some_and(|turn| {
            turn.prompts
                .iter()
                .any(|(_, key, request)| self.is_current(key, request))
        })
    }

    fn is_current(&self, key: &Key, request: &chat::Request) -> bool {
        self.prompts
            .get(key)
            .is_some_and(|tracked| tracked.reviewing && tracked.request == *request)
    }

    /// Whether the reviewer may answer `expected` now, its turn having
    /// ended. A current prompt is settled by this claim, whatever comes of
    /// the answer: the reviewer never takes a prompt up twice.
    pub(super) fn claim(&mut self, key: &Key, expected: &chat::Request) -> Claim {
        if self.is_current(key, expected) {
            let tracked = self.prompts.remove(key).expect("current");
            self.settled.insert(key.clone(), tracked.request);
            Claim::Current
        } else if self.settled.get(key) == Some(expected) {
            Claim::Expired
        } else {
            Claim::Gone
        }
    }

    /// Forgets everything, as when the reviewer is turned off.
    pub(super) fn clear(&mut self) -> Option<Turn> {
        self.prompts.clear();
        self.settled.clear();
        self.turn.take()
    }

    /// Whether anything is waiting on a decision or a deadline.
    pub(super) fn is_active(&self) -> bool {
        self.turn.is_some() || !self.prompts.is_empty()
    }
}

#[cfg(test)]
mod tests;
