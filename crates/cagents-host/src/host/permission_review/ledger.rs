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

/// How long a prompt the reviewer is done with is remembered once no session
/// shows it, in case it reappears, as across a handover or a restart. One
/// still shown is remembered for as long as it waits.
pub(super) const SETTLED_RETENTION_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Clone)]
struct Tracked {
    request: chat::Request,
    seen_ms: u64,
    reviewing: bool,
    /// Whether its session showed it when last looked at. A prompt that
    /// disappears is kept until its window closes, so one that reappears,
    /// as across a session's handover, keeps its first window.
    present: bool,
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
    /// It still waits, unchanged. Carry its deadline to the delivery step.
    Current { deadline_ms: u64 },
    /// The person, or the provider, settled or replaced it first.
    Gone,
    /// Its time ran out and it was left for the person.
    Expired,
    /// It still waits, but its time ran out before it was claimed.
    Late,
}

/// A prompt the reviewer is done with, as the store keeps it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Settled {
    pub(super) key: Key,
    pub(super) request: chat::Request,
    pub(super) at_ms: u64,
}

#[derive(Debug, Default)]
pub(super) struct Ledger {
    prompts: BTreeMap<Key, Tracked>,
    /// Prompts the reviewer is done with, and when. It never takes one up
    /// again, so whatever it left stays the person's. Kept whether or not
    /// the session shows it, until [`SETTLED_RETENTION_MS`].
    settled: BTreeMap<Key, (chat::Request, u64)>,
    turn: Option<Turn>,
}

impl Ledger {
    /// Starts from prompts settled before, as the store kept them.
    pub(super) fn restore(&mut self, settled: impl IntoIterator<Item = Settled>) {
        for settled in settled {
            self.settled
                .insert(settled.key, (settled.request, settled.at_ms));
        }
    }

    /// Takes in every prompt the sessions wait on now: those the reviewer
    /// may answer in `pending`, and those it must leave alone in
    /// `withheld`, such as a session it is turned off for, which are
    /// settled at once. A prompt seen for the first time starts its answer
    /// window. Returns the prompts settled by this look: those whose window
    /// just closed, which are left for the person, and the withheld ones.
    pub(super) fn observe(
        &mut self,
        pending: impl IntoIterator<Item = (TerminalId, chat::Request)>,
        withheld: impl IntoIterator<Item = (TerminalId, chat::Request)>,
        now_ms: u64,
    ) -> Observed {
        let keyed = |(session, request): (TerminalId, chat::Request)| {
            ((session, request.id.clone()), request)
        };
        let pending: BTreeMap<Key, chat::Request> = pending.into_iter().map(keyed).collect();
        let withheld: BTreeMap<Key, chat::Request> = withheld.into_iter().map(keyed).collect();
        let mut newly_settled = Vec::new();
        // A provider may reuse an ID for a later request, as a restarted
        // adapter can; that is a new prompt, so only the same request stays
        // what it was. One still shown stays settled however long it waits;
        // only one gone is forgotten, after a while.
        let shown = |key: &Key| pending.get(key).or_else(|| withheld.get(key));
        self.settled
            .retain(|key, (request, at_ms)| match shown(key) {
                Some(current) if current == request => {
                    // Kept fresh in the store too, which forgets by age.
                    if now_ms.saturating_sub(*at_ms) >= SETTLED_RETENTION_MS / 2 {
                        *at_ms = now_ms;
                        newly_settled.push((key.clone(), request.clone()));
                    }
                    true
                }
                Some(_) => false,
                None => now_ms.saturating_sub(*at_ms) < SETTLED_RETENTION_MS,
            });
        self.prompts.retain(|key, tracked| match shown(key) {
            Some(current) => *current == tracked.request,
            None => true,
        });
        for tracked in self.prompts.values_mut() {
            tracked.present = false;
        }
        for (key, request) in withheld {
            if self.settled.contains_key(&key) {
                continue;
            }
            self.prompts.remove(&key);
            self.settled.insert(key.clone(), (request.clone(), now_ms));
            newly_settled.push((key, request));
        }
        for (key, request) in pending {
            if self.settled.contains_key(&key) {
                continue;
            }
            self.prompts
                .entry(key)
                .and_modify(|tracked| tracked.present = true)
                .or_insert(Tracked {
                    request,
                    seen_ms: now_ms,
                    reviewing: false,
                    present: true,
                });
        }
        let closed: Vec<Key> = self
            .prompts
            .iter()
            .filter(|(_, tracked)| now_ms.saturating_sub(tracked.seen_ms) >= ANSWER_WINDOW_MS)
            .map(|(key, _)| key.clone())
            .collect();
        let mut expired = Vec::new();
        for key in closed {
            let tracked = self.prompts.remove(&key).expect("listed above");
            // One that is gone was answered; only one still waiting is left
            // for the person.
            if tracked.present {
                self.settled
                    .insert(key.clone(), (tracked.request.clone(), now_ms));
                newly_settled.push((key.clone(), tracked.request.clone()));
                expired.push((key, tracked.request));
            }
        }
        Observed {
            expired,
            settled: newly_settled,
        }
    }

    /// Settles every prompt the sessions show now without deciding it, as
    /// when the reviewer is turned on: what already waits is the person's.
    pub(super) fn settle_all(
        &mut self,
        pending: impl IntoIterator<Item = (TerminalId, chat::Request)>,
        now_ms: u64,
    ) -> Vec<(Key, chat::Request)> {
        self.observe(std::iter::empty(), pending, now_ms).settled
    }

    /// The prompts a new turn should decide, oldest first: those still
    /// shown, not being decided already, with enough of their window left.
    pub(super) fn due(&self, now_ms: u64) -> Vec<(Key, chat::Request)> {
        let mut due: Vec<_> = self
            .prompts
            .iter()
            .filter(|(_, tracked)| {
                tracked.present
                    && !tracked.reviewing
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

    /// Whether `request` still waits, unchanged, on the current turn.
    pub(super) fn is_current(&self, key: &Key, request: &chat::Request) -> bool {
        self.prompts.get(key).is_some_and(|tracked| {
            tracked.present && tracked.reviewing && tracked.request == *request
        })
    }

    /// Whether the reviewer may answer `expected` now, its turn having
    /// ended. A current prompt is settled by this claim, whatever comes of
    /// the answer: the reviewer never takes a prompt up twice.
    pub(super) fn claim(&mut self, key: &Key, expected: &chat::Request, now_ms: u64) -> Claim {
        if self.is_current(key, expected) {
            let tracked = self.prompts.remove(key).expect("current");
            let deadline_ms = tracked.seen_ms.saturating_add(ANSWER_WINDOW_MS);
            self.settled.insert(key.clone(), (tracked.request, now_ms));
            if now_ms >= deadline_ms {
                Claim::Late
            } else {
                Claim::Current { deadline_ms }
            }
        } else if self
            .settled
            .get(key)
            .is_some_and(|(request, _)| request == expected)
        {
            Claim::Expired
        } else {
            Claim::Gone
        }
    }

    /// Settles a prompt no turn could be started for, so that it is not
    /// taken up again. True when it was still waiting.
    pub(super) fn settle(&mut self, key: &Key, expected: &chat::Request, now_ms: u64) -> bool {
        let waiting = self
            .prompts
            .get(key)
            .is_some_and(|tracked| tracked.present && tracked.request == *expected);
        if waiting {
            self.prompts.remove(key);
            self.settled.insert(key.clone(), (expected.clone(), now_ms));
        }
        waiting
    }

    /// Forgets the prompts in flight and the turn, as when the reviewer is
    /// turned off. What it settled stays settled.
    pub(super) fn clear(&mut self) -> Option<Turn> {
        self.prompts.clear();
        self.turn.take()
    }

    /// Whether anything is waiting on a decision or a deadline.
    pub(super) fn is_active(&self) -> bool {
        self.turn.is_some() || !self.prompts.is_empty()
    }
}

/// What one look at the sessions settled.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Observed {
    /// Prompts whose answer window closed while they still waited.
    pub(super) expired: Vec<(Key, chat::Request)>,
    /// Every prompt this look settled, those expired included, for the
    /// store to keep, and those it still keeps settled that the store
    /// should keep longer.
    pub(super) settled: Vec<(Key, chat::Request)>,
}

#[cfg(test)]
mod tests;
