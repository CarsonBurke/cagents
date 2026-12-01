//! A window's DevTools relay: the socket it handed the daemon, read and
//! written by a thread each (see [`crate::browser_agent::devtools`]).

use std::{
    io::{BufReader, BufWriter, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{Arc, Mutex, mpsc},
    thread,
};

use super::{
    Bridge,
    hub::{Budget, RELAY_QUEUE, RelayId, RelayLink, ToWindow},
};
use crate::browser_agent::devtools::{self, Kind, Notice, Report};

/// Serves `socket` until it ends.
pub(super) fn attach(bridge: Arc<Bridge>, socket: UnixStream) -> Result<(), String> {
    let reading = socket
        .try_clone()
        .map_err(|error| format!("could not read the browser relay: {error}"))?;
    let ending = socket
        .try_clone()
        .map_err(|error| format!("could not read the browser relay: {error}"))?;
    let (sender, messages) = mpsc::sync_channel::<ToWindow>(RELAY_QUEUE);
    let (queued, waiting) = (Budget::default(), Budget::default());
    let report = Arc::<Mutex<_>>::default();
    let relay = bridge.hub().add_relay(RelayLink {
        sender,
        end: Box::new(move || {
            let _ = ending.shutdown(Shutdown::Both);
        }),
        queued: queued.clone(),
        waiting: waiting.clone(),
        report: report.clone(),
    });
    let write = thread::Builder::new()
        .name("browser-cdp-relay-out".into())
        .spawn(move || send(socket, messages, &queued, &waiting, &report));
    let read = write.and_then(|_| {
        let bridge = bridge.clone();
        thread::Builder::new()
            .name("browser-cdp-relay-in".into())
            .spawn(move || receive(&bridge, relay, reading))
    });
    if let Err(error) = read {
        bridge.hub().remove_relay(relay);
        return Err(format!("could not start the browser relay: {error}"));
    }
    tracing::info!(relay, "a window relays its browser's DevTools");
    Ok(())
}

fn send(
    socket: UnixStream,
    messages: mpsc::Receiver<ToWindow>,
    queued: &Budget,
    waiting: &Budget,
    report: &Mutex<Option<Report>>,
) {
    let mut writer = BufWriter::new(&socket);
    while let Ok(message) = messages.recv() {
        let written = match message {
            ToWindow::Cdp(message) => {
                queued.give(message.len());
                waiting.give(1);
                devtools::write_frame(&mut writer, Kind::Cdp, &message)
            }
            ToWindow::Report => {
                waiting.give(1);
                let latest = report
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                latest.map_or(Ok(()), |latest| {
                    devtools::write_report(&mut writer, &latest)
                })
            }
        }
        .and_then(|()| writer.flush());
        if written.is_err() {
            break;
        }
    }
    let _ = socket.shutdown(Shutdown::Both);
}

fn receive(bridge: &Bridge, relay: RelayId, socket: UnixStream) {
    let mut reader = BufReader::with_capacity(256 * 1024, &socket);
    let mut body = Vec::new();
    loop {
        match devtools::read_frame(&mut reader, &mut body) {
            Ok(Some(Kind::Cdp)) => bridge.hub().relay_message(relay, &body),
            Ok(Some(Kind::Notice)) => match serde_json::from_slice::<Notice>(&body) {
                Ok(notice) => bridge.hub().notice(relay, notice),
                Err(error) => tracing::debug!(%error, "ignored a malformed browser notice"),
            },
            Ok(Some(Kind::Report)) => {
                tracing::debug!("ignored a report from a window, which sends none");
            }
            Ok(None) => break,
            Err(error) => {
                tracing::info!(%error, relay, "a window's browser relay failed");
                break;
            }
        }
    }
    let _ = socket.shutdown(Shutdown::Both);
    bridge.hub().remove_relay(relay);
    tracing::info!(relay, "a window's browser relay ended");
}
