//! Connects the browser host's DevTools to the daemon, through which agents
//! drive the panes they own (see [`crate::browser_agent::devtools`]).
//!
//! The host relays its own DevTools pipe, but only a window knows the daemon:
//! when the host has no socket to it, it asks a window with
//! [`Event::RelayWanted`], which hands one end of a new socket to the daemon
//! and the other to the host. That can wait on the daemon, so a thread does
//! it.
//!
//! [`Event::RelayWanted`]: cagents_browser::protocol::Event::RelayWanted

use std::{
    os::unix::net::UnixStream,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use super::Wake;

/// The sockets this window makes for the host.
#[derive(Default)]
pub(super) struct Handoff {
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    /// The host's end of a socket the daemon took.
    socket: Mutex<Option<UnixStream>>,
    /// A thread is at it.
    busy: AtomicBool,
    /// The last failure to reach the daemon was logged.
    failed: AtomicBool,
}

impl Handoff {
    /// Hands the daemon a new socket, waking the client once [`Self::take`]
    /// has the host's end. The host asks again if none comes.
    pub(super) fn begin(&self, wake: Arc<Wake>) {
        if self.shared.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let shared = self.shared.clone();
        let started = std::thread::Builder::new()
            .name("cagents-cef-relay".into())
            .spawn(move || {
                match handoff() {
                    Ok(socket) => {
                        shared.failed.store(false, Ordering::Relaxed);
                        *shared.socket.lock().unwrap_or_else(PoisonError::into_inner) =
                            Some(socket);
                    }
                    Err(error) if !shared.failed.swap(true, Ordering::Relaxed) => {
                        tracing::info!(%error, "agents can't drive browser panes until the background service is reachable");
                    }
                    Err(_) => {}
                }
                shared.busy.store(false, Ordering::Release);
                wake.wake();
            });
        if let Err(error) = started {
            self.shared.busy.store(false, Ordering::Release);
            tracing::warn!(%error, "could not start connecting the browser to the background service");
        }
    }

    pub(super) fn take(&self) -> Option<UnixStream> {
        self.shared
            .socket
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

fn handoff() -> Result<UnixStream, String> {
    let path = crate::terminal::existing_daemon_socket_path().map_err(|e| e.to_string())?;
    let mut client =
        crate::control::ControlClient::connect(&path).map_err(|error| error.to_string())?;
    let (hosts, daemons) = UnixStream::pair().map_err(|error| error.to_string())?;
    client
        .browser_relay(daemons.into())
        .map_err(|error| error.to_string())?;
    Ok(hosts)
}
