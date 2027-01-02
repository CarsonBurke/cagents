//! Hands the window its conversations' wakes together, on average at most
//! once every [`INTERVAL`].
//!
//! A wake that arrives alone costs the window a rebuild of everything it
//! shows. The daemon paces the output of one conversation, but several visible
//! ones announce theirs at different moments. The shell applies every message
//! waiting for it before it rebuilds, so wakes handed over together usually
//! share one rebuild.

use std::collections::VecDeque;
use std::pin::Pin;
use std::time::Duration;

use cosmic::iced::futures::{Stream, stream};
use tokio::time::{Instant, timeout_at};

use crate::chat::client::Wake;

/// The time between two deliveries while conversations keep publishing. The
/// daemon announces the output of one no more often than this either.
const INTERVAL: Duration = Duration::from_millis(50);

/// Maximum wakes delivered in a single coalesced batch so one update stays
/// bounded even during a large burst.
pub const MAX_BATCH: usize = 64;

type Tagged<T> = (T, Wake);

pub struct Source<T>(pub async_channel::Receiver<Tagged<T>>);

impl<T> PartialEq for Source<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }
}
impl<T> Eq for Source<T> {}
impl<T: 'static> std::hash::Hash for Source<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::any::TypeId::of::<Self>().hash(state);
    }
}

struct Pace<T> {
    receiver: async_channel::Receiver<Tagged<T>>,
    /// Wakes being handed over, in the order they arrived.
    ready: VecDeque<Tagged<T>>,
    /// When the next ones may be. However long the window was quiet, no more
    /// than two deliveries then go at once: the second is there because what
    /// opens or changes a conversation is often followed by its content a
    /// round trip later.
    due: Instant,
}

pub fn stream<T: PartialEq + Send + 'static>(
    source: &Source<T>,
) -> Pin<Box<dyn Stream<Item = Tagged<T>> + Send>> {
    let pace = Pace {
        receiver: source.0.clone(),
        ready: VecDeque::new(),
        due: Instant::now() - INTERVAL,
    };
    Box::pin(stream::unfold(pace, |mut pace| async move {
        if pace.ready.is_empty() {
            pace.gather().await?;
        }
        let wake = pace.ready.pop_front()?;
        Some((wake, pace))
    }))
}

/// Like [`stream`], but yields each gathered burst as one bounded batch of up
/// to [`MAX_BATCH`] deduplicated wakes so the window processes a multi-chat
/// burst in a single update and postlude pass.
pub fn batched_stream<T: PartialEq + Send + 'static>(
    source: &Source<T>,
) -> Pin<Box<dyn Stream<Item = Vec<Tagged<T>>> + Send>> {
    let pace = Pace {
        receiver: source.0.clone(),
        ready: VecDeque::new(),
        due: Instant::now() - INTERVAL,
    };
    Box::pin(stream::unfold(pace, |mut pace| async move {
        if pace.ready.is_empty() {
            pace.gather().await?;
        }
        let count = pace.ready.len().min(MAX_BATCH);
        let batch: Vec<_> = pace.ready.drain(..count).collect();
        if batch.is_empty() {
            return None;
        }
        Some((batch, pace))
    }))
}

impl<T: PartialEq> Pace<T> {
    /// Waits for a wake, then for the others until the next delivery is due or
    /// a connection is lost: a chat that was starting reads the reason from
    /// that wake, and forgets the connection when its start ends without it.
    /// `None` once the channel is closed and empty.
    async fn gather(&mut self) -> Option<()> {
        let first = self.receiver.recv().await.ok()?;
        self.keep(first);
        while !self.lost_connection()
            && let Ok(Ok(wake)) = timeout_at(self.due, self.receiver.recv()).await
        {
            self.keep(wake);
        }
        while let Ok(wake) = self.receiver.try_recv() {
            self.keep(wake);
        }
        // One handed over early, for a lost connection, doesn't put the next
        // off any further than one handed over now.
        let now = Instant::now();
        self.due = self.due.clamp(now - INTERVAL, now) + INTERVAL;
        Some(())
    }

    fn lost_connection(&self) -> bool {
        matches!(self.ready.back(), Some((_, Wake::Disconnected(_))))
    }

    /// Coalesces redundant wakes within a gathered burst without reordering
    /// across connection loss or payload-carrying wakes. `Changed` supersedes
    /// `Observed` for the same conversation, and repeated state-polling wakes
    /// (`Changed`, `Observed`, `Activity`, `Schedule`, `AgentAddresses`,
    /// `Limit`, `AccountUsage`) read the latest state from the handle once.
    fn keep(&mut self, (target, wake): Tagged<T>) {
        // One budget check counts all bodies that have arrived in the window.
        if matches!(wake, Wake::HiddenBodyGrew)
            && self
                .ready
                .iter()
                .any(|(_, wake)| matches!(wake, Wake::HiddenBodyGrew))
        {
            return;
        }
        if let Some((_, last)) = self
            .ready
            .iter_mut()
            .rev()
            .find(|(other, _)| *other == target)
        {
            match (&*last, &wake) {
                (Wake::Changed, Wake::Changed | Wake::Observed)
                | (Wake::Observed, Wake::Observed)
                | (Wake::Activity, Wake::Activity)
                | (Wake::Schedule, Wake::Schedule)
                | (Wake::AgentAddresses, Wake::AgentAddresses)
                | (Wake::Limit, Wake::Limit)
                | (Wake::AccountUsage, Wake::AccountUsage) => return,
                (Wake::Observed, Wake::Changed) => {
                    *last = Wake::Changed;
                    return;
                }
                _ => {}
            }
        }
        self.ready.push_back((target, wake));
    }
}

#[cfg(test)]
mod tests {
    use cosmic::iced::futures::{FutureExt, StreamExt};

    use super::*;
    use crate::model::CardId;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Target {
        card: CardId,
        generation: u64,
    }

    fn target(card: CardId) -> Target {
        Target {
            card,
            generation: 0,
        }
    }

    fn channel() -> (
        async_channel::Sender<Tagged<Target>>,
        Pin<Box<dyn Stream<Item = Tagged<Target>> + Send>>,
    ) {
        let (sender, receiver) = async_channel::unbounded();
        let stream = stream(&Source(receiver));
        (sender, stream)
    }

    /// The conversations whose wakes the stream hands over without waiting.
    fn ready(stream: &mut Pin<Box<dyn Stream<Item = Tagged<Target>> + Send>>) -> Vec<Target> {
        std::iter::from_fn(|| stream.next().now_or_never().flatten())
            .map(|(target, _)| target)
            .collect()
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_quiet_window_is_handed_a_wake_and_what_follows_it_at_once() {
        let (sender, mut stream) = channel();
        let chat = target(CardId::new());
        for _ in 0..2 {
            for _ in 0..2 {
                sender.try_send((chat, Wake::Changed)).unwrap();
                assert_eq!(ready(&mut stream), [chat]);
                tokio::time::advance(INTERVAL / 5).await;
            }
            sender.try_send((chat, Wake::Changed)).unwrap();
            assert_eq!(ready(&mut stream), []);
            tokio::time::advance(INTERVAL).await;
            assert_eq!(ready(&mut stream), [chat]);
            tokio::time::advance(INTERVAL * 2).await;
        }
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn conversations_streaming_at_once_are_handed_over_together() {
        let (sender, mut stream) = channel();
        let chats = [CardId::new(), CardId::new(), CardId::new()].map(target);
        for _ in 0..2 {
            sender.try_send((chats[0], Wake::Changed)).unwrap();
            assert_eq!(ready(&mut stream), [chats[0]]);
        }
        for chat in [chats[1], chats[2], chats[1], chats[0]] {
            tokio::time::advance(INTERVAL / 5).await;
            sender.try_send((chat, Wake::Changed)).unwrap();
            assert_eq!(ready(&mut stream), []);
        }
        tokio::time::advance(INTERVAL / 5).await;
        assert_eq!(ready(&mut stream), [chats[1], chats[2], chats[0]]);
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn one_budget_check_covers_simultaneous_reads() {
        let (sender, mut stream) = channel();
        let [first, second] = [CardId::new(), CardId::new()].map(target);
        sender.try_send((first, Wake::HiddenBodyGrew)).unwrap();
        sender.try_send((second, Wake::Activity)).unwrap();
        sender.try_send((second, Wake::HiddenBodyGrew)).unwrap();
        assert_eq!(ready(&mut stream), [first, second]);
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_lost_connection_is_handed_over_at_once() {
        let (sender, mut stream) = channel();
        let chats = [CardId::new(), CardId::new()].map(target);
        for _ in 0..2 {
            sender.try_send((chats[0], Wake::Changed)).unwrap();
            assert_eq!(ready(&mut stream), [chats[0]]);
        }
        sender.try_send((chats[0], Wake::Changed)).unwrap();
        assert_eq!(ready(&mut stream), []);
        sender
            .try_send((chats[1], Wake::Disconnected("gone".into())))
            .unwrap();
        assert_eq!(ready(&mut stream), chats);

        // However many are lost, the next wake is due as soon as ever.
        for _ in 0..5 {
            sender
                .try_send((chats[1], Wake::Disconnected("gone".into())))
                .unwrap();
            assert_eq!(ready(&mut stream), [chats[1]]);
        }
        sender.try_send((chats[0], Wake::Changed)).unwrap();
        assert_eq!(ready(&mut stream), []);
        tokio::time::advance(INTERVAL).await;
        assert_eq!(ready(&mut stream), [chats[0]]);
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_conversations_wakes_keep_their_order() {
        let (sender, stream) = channel();
        let chat = target(CardId::new());
        for wake in [
            Wake::Changed,
            Wake::Changed,
            Wake::Disconnected("gone".into()),
            Wake::Changed,
        ] {
            sender.try_send((chat, wake)).unwrap();
        }
        drop(sender);
        let kinds: Vec<_> = stream
            .map(|(_, wake)| matches!(wake, Wake::Changed))
            .collect()
            .await;
        assert_eq!(kinds, [true, false, true]);
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn batched_stream_coalesces_burst_and_prefers_changed_over_observed() {
        let (sender, receiver) = async_channel::unbounded();
        let mut stream = batched_stream(&Source(receiver));
        let chats = [CardId::new(), CardId::new(), CardId::new()].map(target);
        // Queue wakes across multiple chats including duplicates and Observed/Changed overlap.
        sender.try_send((chats[0], Wake::Observed)).unwrap();
        sender.try_send((chats[0], Wake::Observed)).unwrap();
        sender.try_send((chats[0], Wake::Changed)).unwrap();
        sender.try_send((chats[0], Wake::Observed)).unwrap();
        sender.try_send((chats[1], Wake::Observed)).unwrap();
        sender.try_send((chats[1], Wake::Observed)).unwrap();
        sender.try_send((chats[2], Wake::Activity)).unwrap();
        sender.try_send((chats[2], Wake::Activity)).unwrap();

        let batch = stream.next().now_or_never().flatten().expect("one batch");
        assert_eq!(batch.len(), 3);
        assert_eq!(batch[0].0, chats[0]);
        assert!(matches!(batch[0].1, Wake::Changed));
        assert_eq!(batch[1].0, chats[1]);
        assert!(matches!(batch[1].1, Wake::Observed));
        assert_eq!(batch[2].0, chats[2]);
        assert!(matches!(batch[2].1, Wake::Activity));
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn batched_stream_caps_each_batch_at_max_batch() {
        let (sender, receiver) = async_channel::unbounded();
        let mut stream = batched_stream(&Source(receiver));
        for _ in 0..(MAX_BATCH + 10) {
            sender
                .try_send((target(CardId::new()), Wake::Observed))
                .unwrap();
        }
        let first = stream.next().now_or_never().flatten().expect("first batch");
        let second = stream
            .next()
            .now_or_never()
            .flatten()
            .expect("second batch");
        assert_eq!(first.len(), MAX_BATCH);
        assert_eq!(second.len(), 10);
    }
}
