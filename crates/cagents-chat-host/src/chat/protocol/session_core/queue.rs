//! Adapter-side buffered queue state machine shared by providers that hold
//! `PromptMode::Queue` messages locally and dispatch them across turn
//! boundaries (`Acp` and `Omp`).

use super::super::QueuedInput;
use crate::chat::{self, Event};
use std::collections::{BTreeMap, VecDeque};

/// Maximum number of buffered + staged + extra-accounted messages a provider
/// queue may hold at once.
pub(crate) const MAX_QUEUED: usize = 32;
/// Maximum serialized payload size across buffered + staged + extra-accounted
/// messages.
pub(crate) const MAX_QUEUED_BYTES: usize = 31 * 1024 * 1024;

/// Why the buffered queue is held between turns rather than starting by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueueHold {
    /// Held because a turn failed for want of sign-in; verified sign-in
    /// recovery on a provider that rereads its sign-in can release it.
    SignIn,
    /// Held by a reader Stop, a usage limit or lack of allowance, or a
    /// returned unread steer. Only the reader's own action releases it.
    Other,
}

impl QueueHold {
    /// Combines two hold reasons; a non-sign-in hold (such as a person's Stop)
    /// always outranks a sign-in hold.
    pub(crate) fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::SignIn, Self::SignIn) => Self::SignIn,
            _ => Self::Other,
        }
    }
}

/// A prompt held in [`BufferedQueue`].
pub(crate) trait QueuedPrompt {
    /// Identifier prefix for messages queued by this adapter (e.g. `"acp-queued"`).
    const PREFIX: &'static str;

    fn input(&self) -> &QueuedInput;
    fn into_input(self) -> QueuedInput;
    fn bytes(&self) -> usize;
}

struct StagedBatch {
    inputs: Vec<QueuedInput>,
    bytes: usize,
}

/// Shared buffered queue state: FIFO waiting prompts, transport-staged prompts
/// awaiting full write confirmation, monotonic queue IDs, hold reason, and
/// next-turn reservation.
pub(crate) struct BufferedQueue<P> {
    tag: String,
    next_id: u64,
    queued: VecDeque<P>,
    staged: BTreeMap<u64, StagedBatch>,
    hold: Option<QueueHold>,
    turn_reserved: bool,
}

impl<P> Default for BufferedQueue<P> {
    fn default() -> Self {
        Self {
            tag: uuid::Uuid::new_v4().simple().to_string()[..8].to_owned(),
            next_id: 0,
            queued: VecDeque::new(),
            staged: BTreeMap::new(),
            hold: None,
            turn_reserved: false,
        }
    }
}

impl<P> BufferedQueue<P> {
    pub(crate) fn is_empty(&self) -> bool {
        self.queued.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.queued.len()
    }

    pub(crate) fn has_staged(&self) -> bool {
        !self.staged.is_empty()
    }

    pub(crate) fn is_reserved(&self) -> bool {
        self.turn_reserved
    }

    pub(crate) fn reserve_next(&mut self) {
        self.turn_reserved = true;
    }

    pub(crate) fn defer(&mut self) {
        self.turn_reserved = false;
    }

    pub(crate) fn hold_reason(&self) -> Option<QueueHold> {
        self.hold
    }

    pub(crate) fn is_held(&self) -> bool {
        self.hold.is_some()
    }

    pub(crate) fn hold(&mut self, reason: QueueHold) {
        self.hold = Some(
            self.hold
                .map_or(reason, |existing| existing.combine(reason)),
        );
    }

    pub(crate) fn set_hold(&mut self, hold: Option<QueueHold>) {
        self.hold = hold;
    }

    pub(crate) fn clear_hold(&mut self) {
        self.hold = None;
    }

    /// Releases a [`QueueHold::SignIn`] hold after verified sign-in recovery
    /// on a provider that rereads its sign-in, reserving the next queued turn
    /// if `can_start` is true and messages are waiting. Returns whether a turn
    /// reservation was newly acquired.
    pub(crate) fn login_recovered(&mut self, rereads_sign_in: bool, can_start: bool) -> bool {
        if !rereads_sign_in || self.hold != Some(QueueHold::SignIn) {
            return false;
        }
        self.hold = None;
        if !self.queued.is_empty() && !self.turn_reserved && can_start {
            self.turn_reserved = true;
            return true;
        }
        false
    }

    pub(crate) fn enqueue(&mut self, prompt: P) {
        self.queued.push_back(prompt);
    }

    pub(crate) fn push_front(&mut self, prompt: P) {
        self.queued.push_front(prompt);
    }

    /// Puts `prompt` right behind the last one that `goes_first` selects, or
    /// at the front where it selects none.
    pub(crate) fn insert_behind(&mut self, prompt: P, goes_first: impl Fn(&P) -> bool) {
        let at = self
            .queued
            .iter()
            .rposition(goes_first)
            .map_or(0, |last| last + 1);
        self.queued.insert(at, prompt);
    }

    /// Takes the prompts `which` selects, in their order.
    pub(crate) fn take_where(&mut self, which: impl Fn(&P) -> bool) -> Vec<P> {
        let (taken, kept) = std::mem::take(&mut self.queued)
            .into_iter()
            .partition::<Vec<_>, _>(which);
        self.queued = kept.into();
        taken
    }

    pub(crate) fn pop_front(&mut self) -> Option<P> {
        self.queued.pop_front()
    }

    pub(crate) fn take_all(&mut self) -> Vec<P> {
        self.queued.drain(..).collect()
    }

    /// Clears reservation and hold state for a conversation switch and returns
    /// any buffered prompts that had not been dispatched.
    pub(crate) fn reset_for_session_change(&mut self) -> Vec<P> {
        self.turn_reserved = false;
        self.hold = None;
        self.take_all()
    }

    pub(crate) fn stage_batch(&mut self, request: u64, inputs: Vec<QueuedInput>, bytes: usize) {
        self.staged.insert(request, StagedBatch { inputs, bytes });
    }

    pub(crate) fn mark_written(&mut self, request: u64) -> bool {
        self.staged.remove(&request).is_some()
    }

    /// Copies queue ID identity and hold state onto a replacement adapter
    /// before fallible initialization, so nothing is lost if initialization fails.
    pub(crate) fn copy_identity_and_hold_to(&self, next: &mut Self) {
        next.next_id = self.next_id;
        next.tag = self.tag.clone();
        next.hold = self.hold;
    }

    /// Moves buffered prompts onto a replacement adapter once initialization
    /// has succeeded.
    pub(crate) fn move_queued_to(&mut self, next: &mut Self) {
        next.queued = std::mem::take(&mut self.queued);
    }
}

#[cfg(test)]
impl<P> std::ops::Index<usize> for BufferedQueue<P> {
    type Output = P;

    fn index(&self, index: usize) -> &Self::Output {
        &self.queued[index]
    }
}

#[cfg(test)]
impl<P> std::ops::IndexMut<usize> for BufferedQueue<P> {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        &mut self.queued[index]
    }
}

impl<P: QueuedPrompt> BufferedQueue<P> {
    pub(crate) fn held_counts(&self, extra_count: usize, extra_bytes: usize) -> (usize, usize) {
        let base_count = self.queued.len() + extra_count;
        let base_bytes = self.queued.iter().map(QueuedPrompt::bytes).sum::<usize>() + extra_bytes;
        self.staged
            .values()
            .fold((base_count, base_bytes), |(count, bytes), staged| {
                (count + staged.inputs.len(), bytes + staged.bytes)
            })
    }

    pub(crate) fn check_capacity(
        &self,
        new_bytes: usize,
        extra_count: usize,
        extra_bytes: usize,
        provider_label: &str,
    ) -> Result<(), String> {
        let (count, held) = self.held_counts(extra_count, extra_bytes);
        if count >= MAX_QUEUED || held + new_bytes > MAX_QUEUED_BYTES {
            return Err(format!(
                "{provider_label} has as many messages waiting as it can hold. Send the queued ones first, or remove one."
            ));
        }
        Ok(())
    }

    pub(crate) fn allocate_id(&mut self) -> String {
        self.next_id += 1;
        format!("{}:{}:{}", P::PREFIX, self.tag, self.next_id)
    }

    /// Whether `id` names a message this queue allocated, whether or not it is
    /// still waiting in `queued`.
    pub(crate) fn owns_id(&self, id: &str) -> bool {
        id.strip_prefix(P::PREFIX)
            .and_then(|rest| rest.strip_prefix(':'))
            .and_then(|rest| rest.strip_prefix(self.tag.as_str()))
            .and_then(|rest| rest.strip_prefix(':'))
            .and_then(|number| number.parse::<u64>().ok())
            .is_some_and(|number| (1..=self.next_id).contains(&number))
    }

    pub(crate) fn contains_id(&self, id: &str) -> bool {
        self.queued
            .iter()
            .any(|prompt| prompt.input().preview.id == id)
    }

    pub(crate) fn remove(&mut self, id: &str) -> Option<P> {
        let position = self
            .queued
            .iter()
            .position(|prompt| prompt.input().preview.id == id)?;
        self.queued.remove(position)
    }

    pub(crate) fn stage_one(&mut self, request: u64, prompt: P) {
        let bytes = prompt.bytes();
        let input = prompt.into_input();
        self.stage_batch(request, vec![input], bytes);
    }

    pub(crate) fn recovery_queue(
        &self,
        between_staged_and_queued: impl IntoIterator<Item = chat::QueuedMessage>,
    ) -> Vec<chat::QueuedMessage> {
        self.staged
            .values()
            .flat_map(|staged| &staged.inputs)
            .map(QueuedInput::recovery)
            .chain(between_staged_and_queued)
            .chain(self.queued.iter().map(|prompt| prompt.input().recovery()))
            .collect()
    }

    pub(crate) fn listing(&self, leading: impl IntoIterator<Item = chat::QueuedMessage>) -> Event {
        Event::QueueChanged(
            leading
                .into_iter()
                .chain(
                    self.queued
                        .iter()
                        .map(|prompt| prompt.input().preview.clone()),
                )
                .take(chat::QueuedMessage::LIMIT)
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestPrompt {
        input: QueuedInput,
        bytes: usize,
    }

    impl QueuedPrompt for TestPrompt {
        const PREFIX: &'static str = "test-queued";

        fn input(&self) -> &QueuedInput {
            &self.input
        }

        fn into_input(self) -> QueuedInput {
            self.input
        }

        fn bytes(&self) -> usize {
            self.bytes
        }
    }

    fn make_prompt(queue: &mut BufferedQueue<TestPrompt>, text: &str, bytes: usize) -> TestPrompt {
        let id = queue.allocate_id();
        TestPrompt {
            input: QueuedInput::new(id, text.into(), Vec::new(), chat::QueueDelivery::NextTurn),
            bytes,
        }
    }

    #[test]
    fn hold_combining_and_login_recovery() {
        let mut queue = BufferedQueue::<TestPrompt>::default();
        let p = make_prompt(&mut queue, "first", 10);
        queue.enqueue(p);

        queue.hold(QueueHold::SignIn);
        assert_eq!(queue.hold_reason(), Some(QueueHold::SignIn));
        // Provider that does not reread sign-in keeps the hold.
        assert!(!queue.login_recovered(false, true));
        assert_eq!(queue.hold_reason(), Some(QueueHold::SignIn));
        // Provider that rereads sign-in releases SignIn hold and reserves next turn.
        assert!(queue.login_recovered(true, true));
        assert!(!queue.is_held());
        assert!(queue.is_reserved());

        // Non-sign-in hold outranks sign-in hold and is never cleared by login_recovered.
        queue.defer();
        queue.hold(QueueHold::SignIn);
        queue.hold(QueueHold::Other);
        assert_eq!(queue.hold_reason(), Some(QueueHold::Other));
        assert!(!queue.login_recovered(true, true));
        assert_eq!(queue.hold_reason(), Some(QueueHold::Other));
        assert!(!queue.is_reserved());
    }

    #[test]
    fn capacity_staging_recovery_and_ownership() {
        let mut queue = BufferedQueue::<TestPrompt>::default();
        let first = make_prompt(&mut queue, "first", 100);
        let first_id = first.input.preview.id.clone();
        let second = make_prompt(&mut queue, "second", 200);
        let second_id = second.input.preview.id.clone();
        assert!(queue.owns_id(&first_id));
        assert!(!queue.owns_id("test-queued:other:1"));

        queue.enqueue(first);
        queue.enqueue(second);
        assert_eq!(queue.held_counts(0, 0), (2, 300));
        assert!(
            queue
                .check_capacity(MAX_QUEUED_BYTES - 299, 0, 0, "Test")
                .is_err()
        );
        assert!(
            queue
                .check_capacity(MAX_QUEUED_BYTES - 300, 0, 0, "Test")
                .is_ok()
        );

        let popped = queue.pop_front().unwrap();
        queue.stage_one(7, popped);
        assert!(queue.has_staged());
        assert_eq!(queue.held_counts(0, 0), (2, 300));
        let recovered = queue.recovery_queue(std::iter::empty());
        assert_eq!(
            recovered
                .iter()
                .map(|m| m.text.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );

        assert!(queue.mark_written(7));
        assert!(!queue.has_staged());
        assert_eq!(queue.held_counts(0, 0), (1, 200));

        assert!(queue.remove(&second_id).is_some());
        assert!(queue.is_empty());
        // Still owned even after removal.
        assert!(queue.owns_id(&second_id));
    }
}
