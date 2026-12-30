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

    /// `Changed` says only that there is a newer snapshot to read, so one that
    /// follows another from the same conversation adds nothing.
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
        let repeats = matches!(wake, Wake::Changed)
            && self
                .ready
                .iter()
                .rev()
                .find(|(other, _)| *other == target)
                .is_some_and(|(_, last)| matches!(last, Wake::Changed));
        if !repeats {
            self.ready.push_back((target, wake));
        }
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
}
