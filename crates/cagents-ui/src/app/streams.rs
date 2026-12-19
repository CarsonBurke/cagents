//! Iced subscription sources and async streams feeding the `Cagents` event loop.

use std::pin::Pin;

use crate::instance;
use crate::lsp::LspEvent;
use crate::session::{SessionSaveHealth, SessionSaveHealthEvent};

use super::{TerminalWakeup, ingress, terminal_adoption, workspace_model_sync};

#[derive(Clone)]
pub(super) struct TerminalWakeSource(pub(super) async_channel::Receiver<TerminalWakeup>);

#[derive(Clone)]
pub(super) struct UiActivationSource(pub(super) async_channel::Receiver<instance::UiActivation>);

/// Hosted terminals observed on the daemon, from the inventory observer thread.
#[derive(Clone)]
pub(super) struct HostedTerminalSource(
    pub(super) async_channel::Receiver<terminal_adoption::InventoryObservation>,
);

impl PartialEq for HostedTerminalSource {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for HostedTerminalSource {}

impl std::hash::Hash for HostedTerminalSource {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&"cagents-hosted-terminals", state);
    }
}

/// Shared workspace model updates, from the observer and publisher threads.
#[derive(Clone)]
pub(super) struct WorkspaceModelSource(
    pub(super) async_channel::Receiver<workspace_model_sync::ModelUpdate>,
);

impl PartialEq for WorkspaceModelSource {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for WorkspaceModelSource {}

impl std::hash::Hash for WorkspaceModelSource {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&"cagents-workspace-model", state);
    }
}

/// The shared model updates, a run at a time: a burst such as an agent
/// spawn's edges, sent while the window applied the one before, arrives as one
/// update and is reconciled once rather than once per edge. See [`ingress`].
pub(super) fn workspace_model_stream(
    source: &WorkspaceModelSource,
) -> Pin<
    Box<
        dyn cosmic::iced::futures::Stream<
                Item = ingress::Arrival<workspace_model_sync::ModelUpdate>,
            > + Send
            + 'static,
    >,
> {
    ingress::gated(source.0.clone())
}

#[derive(Clone)]
pub(super) struct SessionHealthSource(pub(super) async_channel::Receiver<SessionSaveHealthEvent>);

impl PartialEq for TerminalWakeSource {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for TerminalWakeSource {}

impl std::hash::Hash for TerminalWakeSource {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&"cagents-terminal-wakes", state);
    }
}

impl PartialEq for UiActivationSource {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for UiActivationSource {}

impl std::hash::Hash for UiActivationSource {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&"cagents-ui-activation", state);
    }
}

impl PartialEq for SessionHealthSource {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for SessionHealthSource {}

impl std::hash::Hash for SessionHealthSource {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&"cagents-session-save-health", state);
    }
}

/// Keyed by the manager's generation, so replacing the manager - which is how
/// a settings change takes effect, because a shutdown is one-way - rebuilds the
/// subscription onto the new channel instead of leaving it reading a queue
/// nobody writes to.
#[derive(Clone)]
pub(super) struct LspEventSource(pub(super) async_channel::Receiver<LspEvent>, pub(super) u64);

impl PartialEq for LspEventSource {
    fn eq(&self, other: &Self) -> bool {
        self.1 == other.1
    }
}

impl Eq for LspEventSource {}

impl std::hash::Hash for LspEventSource {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&"cagents-language-server-events", state);
        std::hash::Hash::hash(&self.1, state);
    }
}

pub(super) fn terminal_wake_stream(
    source: &TerminalWakeSource,
) -> Pin<Box<dyn cosmic::iced::futures::Stream<Item = TerminalWakeup> + Send + 'static>> {
    Box::pin(cosmic::iced::futures::stream::unfold(
        source.0.clone(),
        |receiver| async move { receiver.recv().await.ok().map(|wake| (wake, receiver)) },
    ))
}

pub(super) fn hosted_terminal_stream(
    source: &HostedTerminalSource,
) -> Pin<
    Box<
        dyn cosmic::iced::futures::Stream<Item = terminal_adoption::InventoryObservation>
            + Send
            + 'static,
    >,
> {
    Box::pin(cosmic::iced::futures::stream::unfold(
        source.0.clone(),
        |receiver| async move {
            receiver
                .recv()
                .await
                .ok()
                .map(|observed| (observed, receiver))
        },
    ))
}

pub(super) fn ui_activation_stream(
    source: &UiActivationSource,
) -> Pin<Box<dyn cosmic::iced::futures::Stream<Item = instance::UiActivation> + Send + 'static>> {
    Box::pin(cosmic::iced::futures::stream::unfold(
        source.0.clone(),
        |receiver| async move {
            receiver
                .recv()
                .await
                .ok()
                .map(|activation| (activation, receiver))
        },
    ))
}

pub(super) fn session_health_stream(
    source: &SessionHealthSource,
) -> Pin<Box<dyn cosmic::iced::futures::Stream<Item = SessionSaveHealthEvent> + Send + 'static>> {
    Box::pin(cosmic::iced::futures::stream::unfold(
        (source.0.clone(), false),
        |(receiver, ended)| async move {
            if ended {
                return None;
            }
            match receiver.recv().await {
                Ok(event) => {
                    let ended = matches!(event.health, SessionSaveHealth::WriterUnavailable);
                    Some((event, (receiver, ended)))
                }
                Err(_) => Some((
                    SessionSaveHealthEvent {
                        revision: u64::MAX,
                        health: SessionSaveHealth::WriterUnavailable,
                        last_successful_flush_at_unix_ms: None,
                        // The writer is gone, and with it every write it held;
                        // the unavailable notice already says nothing saves.
                        quarantined: Vec::new(),
                    },
                    (receiver, true),
                )),
            }
        },
    ))
}
