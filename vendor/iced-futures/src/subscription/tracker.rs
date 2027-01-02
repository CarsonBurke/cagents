use crate::subscription::{Event, Hasher, Recipe};
use crate::{BoxFuture, MaybeSend};

mod queue;

use futures::channel::mpsc;
use futures::sink::{Sink, SinkExt};
use rustc_hash::FxHashMap;

use std::hash::Hasher as _;

/// A registry of subscription streams.
///
/// If you have an application that continuously returns a [`Subscription`],
/// you can use a [`Tracker`] to keep track of the different recipes and keep
/// its executions alive.
///
/// [`Subscription`]: crate::Subscription
#[derive(Debug, Default)]
pub struct Tracker {
    subscriptions: FxHashMap<u64, Execution>,
    generation: u64,
}

#[derive(Debug)]
pub struct Execution {
    _cancel: futures::channel::oneshot::Sender<()>,
    listener: Option<queue::Sender>,
    generation: u64,
}

impl Tracker {
    /// Creates a new empty [`Tracker`].
    pub fn new() -> Self {
        Self {
            subscriptions: FxHashMap::default(),
            generation: 0,
        }
    }

    /// Updates the [`Tracker`] with the given [`Subscription`].
    ///
    /// A [`Subscription`] can cause new streams to be spawned or old streams
    /// to be closed.
    ///
    /// The [`Tracker`] keeps track of these streams between calls to this
    /// method:
    ///
    /// - If the provided [`Subscription`] contains a new [`Recipe`] that is
    ///   currently not being run, it will spawn a new stream and keep it alive.
    /// - On the other hand, if a [`Recipe`] is currently in execution and the
    ///   provided [`Subscription`] does not contain it anymore, then the
    ///   [`Tracker`] will close and drop the relevant stream.
    ///
    /// It returns a list of futures that need to be spawned to materialize
    /// the [`Tracker`] changes.
    ///
    /// [`Recipe`]: crate::subscription::Recipe
    /// [`Subscription`]: crate::Subscription
    pub fn update<Message, Receiver>(
        &mut self,
        recipes: impl Iterator<Item = Box<dyn Recipe<Output = Message>>>,
        receiver: Receiver,
    ) -> Vec<BoxFuture<()>>
    where
        Message: 'static + MaybeSend,
        Receiver: 'static
            + Sink<Message, Error = mpsc::SendError>
            + Unpin
            + MaybeSend
            + Clone,
    {
        use futures::stream::StreamExt;

        let mut futures: Vec<BoxFuture<()>> = Vec::new();
        let next = self.generation.wrapping_add(1);
        let generation = if next == 0 {
            for execution in self.subscriptions.values_mut() {
                execution.generation = 0;
            }
            1
        } else {
            next
        };
        self.generation = generation;

        for recipe in recipes {
            let id = {
                let mut hasher = Hasher::default();
                recipe.hash(&mut hasher);

                hasher.finish()
            };

            if let Some(execution) = self.subscriptions.get_mut(&id) {
                execution.generation = generation;
                continue;
            }

            let (cancel, mut canceled) = futures::channel::oneshot::channel();

            let (event_sender, event_receiver) = queue::channel();

            let mut receiver = receiver.clone();
            let mut stream = recipe.stream(event_receiver.boxed());

            let future = async move {
                loop {
                    let select =
                        futures::future::select(&mut canceled, stream.next());

                    match select.await {
                        futures::future::Either::Left(_)
                        | futures::future::Either::Right((None, _)) => break,
                        futures::future::Either::Right((Some(message), _)) => {
                            let _ = receiver.send(message).await;
                        }
                    }
                }
            };

            let _ = self.subscriptions.insert(
                id,
                Execution {
                    _cancel: cancel,
                    listener: if event_sender.is_closed() {
                        None
                    } else {
                        Some(event_sender)
                    },
                    generation,
                },
            );

            futures.push(Box::pin(future));
        }

        self.subscriptions
            .retain(|_, execution| execution.generation == generation);

        futures
    }

    /// Broadcasts an event to the subscriptions currently alive.
    ///
    /// A subscription's [`Recipe::stream`] always receives a stream of events
    /// as input. This stream can be used by some subscription to listen to
    /// shell events.
    ///
    /// This method publishes the given event to all the subscription streams
    /// currently open.
    ///
    /// [`Recipe::stream`]: crate::subscription::Recipe::stream
    pub fn broadcast(&mut self, event: Event) {
        self.subscriptions
            .values()
            .filter_map(|connection| connection.listener.as_ref())
            .for_each(|listener| listener.send(event.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BoxStream;
    use crate::subscription::EventStream;
    use std::hash::Hash;

    struct DummyRecipe(u64);

    impl Recipe for DummyRecipe {
        type Output = u64;

        fn hash(&self, state: &mut Hasher) {
            self.0.hash(state);
        }

        fn stream(self: Box<Self>, _input: EventStream) -> BoxStream<Self::Output> {
            Box::pin(futures::stream::pending())
        }
    }

    fn recipes(ids: &[u64]) -> impl Iterator<Item = Box<dyn Recipe<Output = u64>>> + '_ {
        ids.iter()
            .map(|&id| Box::new(DummyRecipe(id)) as Box<dyn Recipe<Output = u64>>)
    }

    #[test]
    fn tracker_update_starts_keeps_dedups_and_drops_across_generations() {
        let (sender, _receiver) = mpsc::channel(4);
        let mut tracker = Tracker::new();

        // Start two recipes; duplicate id in the same call spawns only once.
        let spawned = tracker.update(recipes(&[1, 2, 1]), sender.clone());
        assert_eq!(spawned.len(), 2);
        assert_eq!(tracker.subscriptions.len(), 2);

        // Steady-state update keeps both without spawning new futures.
        let spawned = tracker.update(recipes(&[2, 1]), sender.clone());
        assert!(spawned.is_empty());
        assert_eq!(tracker.subscriptions.len(), 2);

        // Dropping recipe 1 and adding recipe 3 spawns only 3 and retains 2 & 3.
        let mut kept_and_dropped = tracker.update(recipes(&[2, 3]), sender.clone());
        assert_eq!(kept_and_dropped.len(), 1);
        assert_eq!(tracker.subscriptions.len(), 2);
        drop(kept_and_dropped.pop());

        // Generation wraparound from `u64::MAX` still retains active entries
        // and drops absent ones.
        tracker.generation = u64::MAX;
        let spawned = tracker.update(recipes(&[3, 4]), sender);
        assert_eq!(spawned.len(), 1);
        assert_eq!(tracker.subscriptions.len(), 2);
        assert_eq!(tracker.generation, 1);
    }
}
