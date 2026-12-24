//! What a phone needs to know to reach this computer, and whether one is
//! connected: read from the system, off the UI thread.
//!
//! The daemon keeps the addresses of its live SSH mobile bridges. The
//! network and pairing probes read this computer's own settings.

use std::net::Ipv4Addr;

use cagents::{
    control::ControlClient,
    mobile::{
        pairing::{AuthorizedKeys, Phone},
        phones::{self, Paired},
        reach::{
            self,
            fixture::{self, Fixture},
        },
    },
};

pub use cagents::mobile::reach::{Network, Tailscale};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Tailscale,
    Lan,
    Other,
}

/// A phone connected now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connection {
    /// The phone's address.
    pub from: String,
    pub route: Route,
}

/// What the status bar and the popover show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub phones: Result<Vec<Paired>, String>,
    /// Why the daemon can't say which of `phones` are allowed, if it can't:
    /// none of them then says it is.
    pub unknown: Option<String>,
    /// Why pairing can't change `authorized_keys`, if it can't.
    pub unwritable: Option<String>,
    pub connections: Vec<Connection>,
    /// Read only while the popover is open; `None` until then.
    pub network: Option<Network>,
    pub devices: super::devices::Devices,
}

/// Read the status; the network too when `network`.
pub(crate) fn probe(network: bool) -> Status {
    let fixture = fixture::read();
    let keys = AuthorizedKeys::of_user();
    let (phones, unwritable) = match &keys {
        Ok(keys) => (
            keys.phones()
                .map_err(|error| format!("Couldn't read {}: {error}", keys.path().display())),
            keys.unwritable(),
        ),
        Err(error) => (Err(error.to_string()), Some(error.to_string())),
    };
    let (phones, unknown) = match phones {
        Ok(phones) => {
            let (phones, unknown) = allowed(phones);
            (Ok(phones), unknown)
        }
        Err(error) => (Err(error), None),
    };
    let network = network.then(reach::network);
    let connections = fixture
        .as_ref()
        .and_then(|fixture| fixture_connections(fixture, network.as_ref()))
        .unwrap_or_else(|| read_connections(network.as_ref()));
    Status {
        phones,
        unknown,
        unwritable,
        connections,
        network,
        devices: super::devices::Devices::read(),
    }
}

pub(super) fn fixture_connection_count() -> Option<usize> {
    Some(fixture::read()?.connections?.len())
}

/// This computer's daemon, whichever device the window shows.
pub(super) fn daemon() -> Result<ControlClient, String> {
    let socket =
        cagents::terminal::ipc::local_daemon_socket_path().map_err(|error| error.to_string())?;
    ControlClient::connect(&socket).map_err(|error| error.to_string())
}

/// What each phone may do, or why that isn't known.
fn allowed(phones: Vec<Phone>) -> (Vec<Paired>, Option<String>) {
    if phones.is_empty() {
        return (Vec::new(), None);
    }
    match daemon().and_then(|mut daemon| phones::paired(&mut daemon, phones.clone())) {
        Ok(paired) => (paired, None),
        Err(error) => {
            let unknown = phones.into_iter().map(|phone| Paired {
                phone,
                allowed: None,
            });
            (unknown.collect(), Some(error))
        }
    }
}

fn read_connections(network: Option<&Network>) -> Vec<Connection> {
    let endpoints = daemon()
        .ok()
        .and_then(|mut client| client.mobile_bridges(true).ok())
        .map_or_else(Vec::new, |(_, endpoints)| endpoints);
    let mut connections: Vec<_> = endpoints
        .into_iter()
        .map(|endpoint| {
            let from = endpoint.from.to_string();
            Connection {
                route: route(&endpoint.to.to_string(), &from, network),
                from,
            }
        })
        .collect();
    connections.sort_by(|a, b| a.from.cmp(&b.from));
    connections
}

// ---------------------------------------------------------------------------
// Connected phones
// ---------------------------------------------------------------------------

fn route(server: &str, client: &str, network: Option<&Network>) -> Route {
    let in_tailscale_range = |address: &str| {
        address
            .parse::<Ipv4Addr>()
            .is_ok_and(|address| address.octets()[0] == 100 && address.octets()[1] & 0xc0 == 64)
            || address.starts_with("fd7a:115c:a1e0:")
    };
    if in_tailscale_range(server) || in_tailscale_range(client) {
        return Route::Tailscale;
    }
    if network.is_some_and(|network| network.lan.iter().any(|address| address == server))
        || server
            .parse::<Ipv4Addr>()
            .is_ok_and(|address| address.is_private())
    {
        return Route::Lan;
    }
    Route::Other
}

/// The connected phones a fixture stands in for, if it does.
fn fixture_connections(fixture: &Fixture, network: Option<&Network>) -> Option<Vec<Connection>> {
    let connections = fixture.connections.as_ref()?;
    // The address a phone reaches outside Tailscale, as a real bridge's SSH
    // connection reports it.
    let server = fixture.lan.first().map_or("", String::as_str);
    Some(
        connections
            .iter()
            .map(|from| Connection {
                route: route(server, from, network),
                from: from.clone(),
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fixture_connection_takes_the_route_a_real_bridge_would() {
        let fixture: Fixture = serde_json::from_str(
            r#"{"lan":["192.168.1.20"],"connections":["192.168.1.44","100.88.1.4"]}"#,
        )
        .unwrap();
        let routes: Vec<Route> = fixture_connections(&fixture, None)
            .unwrap()
            .into_iter()
            .map(|connection| connection.route)
            .collect();
        assert_eq!(routes, [Route::Lan, Route::Tailscale]);
    }
}
