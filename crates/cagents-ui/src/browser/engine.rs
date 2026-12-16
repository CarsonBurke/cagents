//! The engine that serves this process's browser cards.
//!
//! Every card registers with the selected engine's thread, which it shares
//! with every other card: CEF's client thread by default, and Servo's engine
//! thread when `CAGENTS_BROWSER_ENGINE=servo` selects it.

use std::sync::Arc;

use crossbeam_channel::Sender;

use super::{
    AgentPane, BrowserError, BrowserRestoreState,
    fallback::WaylandSubsurfaceFactory,
    handle::{CommandMailbox, EventBus},
};

/// Registration of one browser card on the selected engine's thread.
pub(crate) struct Registration {
    pub mailbox: Arc<CommandMailbox>,
    pub events: Arc<EventBus>,
    pub restore: BrowserRestoreState,
    pub visible: bool,
    pub fallback_factory: Option<Arc<dyn WaylandSubsurfaceFactory>>,
    /// Held by the engine for as long as this card owns any engine or Wayland
    /// resource. Nothing is ever sent on it: `BrowserHandle::shutdown` waits
    /// for the paired receiver to disconnect, which is what replaces joining a
    /// per-card thread.
    pub teardown: Sender<()>,
}

/// Hands a card to the selected engine's thread, starting that thread if it
/// is not already running.
///
/// `agent` names the agent's pane this is, whose page runs in the agent's
/// profile, apart from the person's.
pub(crate) fn register(
    registration: Registration,
    agent: Option<AgentPane>,
) -> Result<(), BrowserError> {
    if super::cef::selected() {
        super::cef::register(registration, agent)
    } else {
        super::servo::register(registration, agent)
    }
}

/// Whether this is the engine thread, which a card's teardown must not wait
/// on.
pub(crate) fn on_engine_thread() -> bool {
    crate::runtime_state::on_browser_engine_thread()
}

/// Final-process cleanup, installed around the native application's run loop.
///
/// Individual card/window teardown must still release Wayland parents first.
/// This guard then stops each engine and waits for its own shutdown on its
/// owning thread, before main returns to C/C++ process destructors. Closing
/// the last tab deliberately does not perform this irreversible step.
pub struct ProcessShutdown;

impl Drop for ProcessShutdown {
    fn drop(&mut self) {
        super::servo::shutdown();
        super::cef::shutdown();
    }
}
