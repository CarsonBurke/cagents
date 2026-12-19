//! Window-level bridge for the person's CEF downloads (#8120).
//!
//! Downloads outlive the browser pane that started them: a single process-wide
//! bridge connects the window's download strip to the shared CEF client thread,
//! lazily without starting the browser thread until a browser pane opens.

use std::{
    collections::VecDeque,
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use super::{DownloadDecision, DownloadId, DownloadUpdate, handle::Waker};

const DOWNLOAD_EVENT_CAPACITY: usize = 128;
static DOWNLOAD_BUS_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub(crate) enum DownloadCommand {
    Decide {
        id: DownloadId,
        decision: DownloadDecision,
    },
    Retry {
        id: DownloadId,
        url: String,
    },
    CancelAll,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DownloadEvent {
    pub id: DownloadId,
    pub update: DownloadUpdate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CoalesceKey {
    Progress(DownloadId),
    Refused,
}

fn coalesce_key(event: &DownloadEvent) -> Option<CoalesceKey> {
    match &event.update {
        DownloadUpdate::Refused { .. } => Some(CoalesceKey::Refused),
        update if !update.is_edge() => Some(CoalesceKey::Progress(event.id)),
        _ => None,
    }
}

/// Bounded, coalescing event bus for window-level download updates.
///
/// Download starts and ends (`is_edge`) are never dropped, while intermediate
/// progress/interruption updates coalesce per download and repeated refusals
/// coalesce to the latest.
#[derive(Debug)]
pub(crate) struct DownloadEventBus {
    id: u64,
    queue: Mutex<VecDeque<DownloadEvent>>,
    wake_tx: async_channel::Sender<()>,
    wake_rx: async_channel::Receiver<()>,
}

impl DownloadEventBus {
    pub(crate) fn new() -> Arc<Self> {
        let (wake_tx, wake_rx) = async_channel::bounded(1);
        Arc::new(Self {
            id: DOWNLOAD_BUS_ID.fetch_add(1, Ordering::Relaxed),
            queue: Mutex::new(VecDeque::with_capacity(DOWNLOAD_EVENT_CAPACITY)),
            wake_tx,
            wake_rx,
        })
    }

    pub(crate) fn publish(&self, id: DownloadId, update: DownloadUpdate) -> bool {
        let event = DownloadEvent { id, update };
        let key = coalesce_key(&event);
        let mut queue = self.queue();

        if let Some(key) = key
            && let Some(index) = queue
                .iter()
                .position(|queued| coalesce_key(queued) == Some(key))
        {
            queue[index] = event;
            drop(queue);
            let _ = self.wake_tx.try_send(());
            return true;
        }

        if event.update.is_edge() {
            queue.push_back(event);
            drop(queue);
            let _ = self.wake_tx.try_send(());
            return true;
        }

        if queue.len() >= DOWNLOAD_EVENT_CAPACITY {
            return false;
        }

        queue.push_back(event);
        drop(queue);
        let _ = self.wake_tx.try_send(());
        true
    }

    #[cfg(test)]
    pub(crate) fn try_recv(&self) -> Result<DownloadEvent, async_channel::TryRecvError> {
        self.queue()
            .pop_front()
            .ok_or(async_channel::TryRecvError::Empty)
    }

    async fn recv(&self) -> Option<DownloadEvent> {
        loop {
            let event = self.queue().pop_front();
            if event.is_some() {
                return event;
            }
            self.wake_rx.recv().await.ok()?;
        }
    }

    fn queue(&self) -> std::sync::MutexGuard<'_, VecDeque<DownloadEvent>> {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Shared channel pair between the window's [`BrowserDownloadsHandle`] and the
/// CEF client thread.
#[derive(Debug)]
pub(crate) struct DownloadBridge {
    commands: Mutex<VecDeque<DownloadCommand>>,
    waker: Mutex<Option<Waker>>,
    events: Arc<DownloadEventBus>,
}

impl DownloadBridge {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            commands: Mutex::new(VecDeque::new()),
            waker: Mutex::new(None),
            events: DownloadEventBus::new(),
        })
    }

    pub(crate) fn send(&self, command: DownloadCommand) {
        self.commands().push_back(command);
        self.wake();
    }

    pub(crate) fn try_recv(&self) -> Option<DownloadCommand> {
        self.commands().pop_front()
    }

    pub(crate) fn set_waker(&self, waker: Option<Waker>) {
        let has_waker = waker.is_some();
        *self
            .waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = waker;
        if has_waker && !self.commands().is_empty() {
            self.wake();
        }
    }

    pub(crate) fn publish(&self, id: DownloadId, update: DownloadUpdate) {
        if !self.events.publish(id, update) {
            tracing::debug!(?id, "a download's progress waits for the next");
        }
    }

    #[cfg(test)]
    pub(crate) fn events(&self) -> &Arc<DownloadEventBus> {
        &self.events
    }

    fn wake(&self) {
        if let Some(Waker(wake)) = self
            .waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            wake();
        }
    }

    fn commands(&self) -> std::sync::MutexGuard<'_, VecDeque<DownloadCommand>> {
        self.commands
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

static LIVE_BRIDGE: OnceLock<Arc<DownloadBridge>> = OnceLock::new();

/// Returns the process-wide bridge shared with the CEF client thread without
/// starting that thread.
pub(crate) fn live_bridge() -> Arc<DownloadBridge> {
    Arc::clone(LIVE_BRIDGE.get_or_init(DownloadBridge::new))
}

#[derive(Clone)]
struct SubscriptionSource(Arc<DownloadEventBus>);

impl PartialEq for SubscriptionSource {
    fn eq(&self, other: &Self) -> bool {
        self.0.id == other.0.id
    }
}

impl Eq for SubscriptionSource {}

impl std::hash::Hash for SubscriptionSource {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.0.id, state);
    }
}

fn event_stream(
    source: &SubscriptionSource,
) -> Pin<Box<dyn cosmic::iced::futures::Stream<Item = (DownloadId, DownloadUpdate)> + Send + 'static>>
{
    Box::pin(cosmic::iced::futures::stream::unfold(
        source.0.clone(),
        |events| async move {
            events
                .recv()
                .await
                .map(|event| ((event.id, event.update), events))
        },
    ))
}

/// Window-owned handle for steering and observing the person's CEF downloads.
#[derive(Clone)]
pub struct BrowserDownloadsHandle {
    bridge: Arc<DownloadBridge>,
}

impl std::fmt::Debug for BrowserDownloadsHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BrowserDownloadsHandle")
            .finish_non_exhaustive()
    }
}

impl BrowserDownloadsHandle {
    /// Connects to the process's CEF download bridge lazily (does not spawn
    /// the browser client thread).
    pub fn live() -> Self {
        Self {
            bridge: live_bridge(),
        }
    }

    /// An isolated bridge for parallel unit tests.
    #[cfg(test)]
    pub(crate) fn fixture() -> Self {
        Self {
            bridge: DownloadBridge::new(),
        }
    }

    /// Where download `id` goes, or that it stops.
    pub fn decide(&self, id: DownloadId, decision: DownloadDecision) {
        self.bridge.send(DownloadCommand::Decide { id, decision });
    }

    /// Downloads `url` again through a live person browser pane, reporting
    /// [`DownloadUpdate::RetryStarted`] or [`DownloadUpdate::RetryUnavailable`]
    /// against `id`.
    pub fn retry(&self, id: DownloadId, url: String) {
        self.bridge.send(DownloadCommand::Retry { id, url });
    }

    /// Cancels all active downloads and closes any retired download-holder
    /// panes when the window tears down.
    pub fn cancel_all(&self) {
        self.bridge.send(DownloadCommand::CancelAll);
    }

    /// Subscribes the window to download updates from every open or retired
    /// person browser pane.
    pub fn subscription(&self) -> cosmic::iced::Subscription<(DownloadId, DownloadUpdate)> {
        cosmic::iced::Subscription::run_with(
            SubscriptionSource(self.bridge.events.clone()),
            event_stream,
        )
    }

    /// The download decisions sent so far, in order.
    #[cfg(test)]
    pub(crate) fn sent_decisions(&self) -> Vec<(DownloadId, DownloadDecision)> {
        let mut commands = self.bridge.commands();
        let mut decisions = Vec::new();
        let mut kept = VecDeque::new();
        while let Some(command) = commands.pop_front() {
            match command {
                DownloadCommand::Decide { id, decision } => decisions.push((id, decision)),
                other => kept.push_back(other),
            }
        }
        *commands = kept;
        decisions
    }

    /// The retry requests sent so far, in order.
    #[cfg(test)]
    pub(crate) fn sent_retries(&self) -> Vec<(DownloadId, String)> {
        let mut commands = self.bridge.commands();
        let mut retries = Vec::new();
        let mut kept = VecDeque::new();
        while let Some(command) = commands.pop_front() {
            match command {
                DownloadCommand::Retry { id, url } => retries.push((id, url)),
                other => kept.push_back(other),
            }
        }
        *commands = kept;
        retries
    }

    /// Whether `cancel_all` was sent since the last check.
    #[cfg(test)]
    pub(crate) fn take_cancel_all(&self) -> bool {
        let mut commands = self.bridge.commands();
        let mut saw = false;
        let mut kept = VecDeque::new();
        while let Some(command) = commands.pop_front() {
            match command {
                DownloadCommand::CancelAll => saw = true,
                other => kept.push_back(other),
            }
        }
        *commands = kept;
        saw
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_queue_keeps_every_download_s_start_and_end_and_its_latest_progress() {
        let events = DownloadEventBus::new();
        // Distinct progress entries fill the queue up to capacity.
        for sequence in 0..DOWNLOAD_EVENT_CAPACITY {
            assert!(events.publish(
                DownloadId::fixture(sequence as u64 + 100),
                DownloadUpdate::Progress {
                    received: sequence as u64,
                    total: None,
                },
            ));
        }
        assert!(events.publish(
            DownloadId::fixture(1),
            DownloadUpdate::Started {
                name: "report.zip".into(),
                url: "https://example.test/report.zip".into(),
                total: None,
                unasked: false,
            },
        ));
        for received in [10, 20, 30] {
            events.publish(
                DownloadId::fixture(1),
                DownloadUpdate::Progress {
                    received,
                    total: None,
                },
            );
        }
        assert!(events.publish(
            DownloadId::fixture(1),
            DownloadUpdate::Finished {
                path: "/cache/report.zip".into(),
                bytes: 30,
            },
        ));

        let downloads = std::iter::from_fn(|| events.try_recv().ok())
            .filter(|event| event.id == DownloadId::fixture(1))
            .map(|event| (event.id, event.update))
            .collect::<Vec<_>>();
        assert!(
            matches!(
                downloads.as_slice(),
                [
                    (_, DownloadUpdate::Started { .. }),
                    (_, DownloadUpdate::Finished { bytes: 30, .. }),
                ]
            ),
            "{downloads:?}"
        );
    }

    #[test]
    fn repeated_download_refusals_coalesce_to_the_latest() {
        let events = DownloadEventBus::new();
        for (id, name) in [(1, "a.zip"), (2, "b.zip"), (3, "c.zip")] {
            assert!(events.publish(
                DownloadId::fixture(id),
                DownloadUpdate::Refused { name: name.into() },
            ));
        }
        let refused = std::iter::from_fn(|| events.try_recv().ok())
            .map(|event| match event.update {
                DownloadUpdate::Refused { name } => name,
                other => panic!("{other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(refused, ["c.zip"]);
    }

    #[test]
    fn a_download_s_progress_is_replaced_in_place_by_its_own_alone() {
        let events = DownloadEventBus::new();
        for received in [1, 2, 3] {
            assert!(events.publish(
                DownloadId::fixture(1),
                DownloadUpdate::Progress {
                    received,
                    total: None,
                },
            ));
            assert!(events.publish(
                DownloadId::fixture(2),
                DownloadUpdate::Progress {
                    received: received * 10,
                    total: None,
                },
            ));
        }
        let queued = std::iter::from_fn(|| events.try_recv().ok())
            .map(|event| match event.update {
                DownloadUpdate::Progress { received, .. } => received,
                other => panic!("{other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(queued, [3, 30]);
    }
}
