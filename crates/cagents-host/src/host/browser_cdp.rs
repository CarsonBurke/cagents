//! Lets agents drive the browser panes they control over the Chrome
//! DevTools Protocol, through a loopback endpoint the daemon serves.
//! See `docs/agent-execution.md#browser-panes`.

mod endpoint;
#[allow(dead_code)] // WIP: wired up once the relay lands.
mod policy;
mod service;

use std::sync::Arc;

pub(in crate::host) use endpoint::Grant;
pub(in crate::host) use service::Service;

use super::state::SharedHost;

/// A one-use endpoint URL for `grant`, starting the endpoint the first time.
pub(in crate::host) fn mint(host: &SharedHost, grant: Grant) -> Result<String, String> {
    let service = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .browser_cdp
            .get_or_insert_with(|| {
                let host = Arc::downgrade(host);
                Service::new(Arc::new(move |grant, socket| {
                    if let Some(host) = host.upgrade() {
                        relay(&host, grant, socket);
                    }
                }))
            })
            .clone()
    };
    service.mint(grant)
}

// WIP: replaced by the relay to the panes' DevTools sessions.
fn relay(
    _host: &SharedHost,
    _grant: Grant,
    mut socket: tungstenite::WebSocket<std::net::TcpStream>,
) {
    let _ = socket.close(None);
}
