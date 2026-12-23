//! The iroh endpoint at each end of a link.
pub mod connect;
pub mod pair;
pub mod serve;
pub mod tunnel;
mod wire;

use crate::{PeerId, failure::Failure};
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayConfig, RelayMap, RelayMode, RelayUrl, SecretKey,
    TransportAddr,
    dns::DnsResolver,
    endpoint::{ConnectError, ConnectingError, Connection, ConnectionError, presets},
};
use std::{
    io,
    net::{SocketAddr, UdpSocket},
    path::Path,
    time::Duration,
};

/// Carries streams to the SSH server.
const SSH: &[u8] = b"cagents-ssh/1";
/// Pairs, and is spoken only while an invitation is open.
const PAIR: &[u8] = b"cagents-pair/1";

/// The peer is not on this computer's list. Sent inside the encrypted
/// connection, so nobody on the way can pretend the computer said it.
const NOT_LISTED: u32 = 1;
/// No open invitation has the secret the peer sent.
const NO_INVITATION: u32 = 2;
/// The person declined.
const DECLINED: u32 = 3;
/// A side stopped waiting for the person or the other computer.
const TOO_LONG: u32 = 4;

/// How long reaching a computer may take. Shorter than SSH's own connect
/// timeout, so that the reason is reported before SSH gives up.
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
/// iroh ends a connection that hears nothing for this long. After a sleep at
/// least this long, the other computer has forgotten the connection.
const FORGOTTEN: Duration = Duration::from_secs(30);

/// Starts an endpoint that finds others only through the addresses and relays
/// it is given: it publishes nothing and has no relay of its own. The one thing
/// it looks up is a relay's name.
async fn bind(
    key: SecretKey,
    relays: Vec<RelayUrl>,
    listen: &[SocketAddr],
    alpns: Vec<Vec<u8>>,
) -> io::Result<Endpoint> {
    let relay = if relays.is_empty() {
        RelayMode::Disabled
    } else {
        RelayMode::Custom(RelayMap::from_iter(
            relays.into_iter().map(RelayConfig::from),
        ))
    };
    let mut builder = Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .alpns(alpns)
        // Without this iroh asks public servers when the system's own don't
        // answer, which tells them who uses which relay.
        .dns_resolver(
            DnsResolver::builder()
                .with_system_defaults()
                .disable_fallback()
                .build(),
        )
        .relay_mode(relay);
    if !listen.is_empty() {
        builder = builder.clear_ip_transports();
    }
    for address in listen {
        // A computer may have only one of IPv4 and IPv6, but a port that is
        // taken must not leave it listening nowhere anyone would look.
        builder = builder
            .bind_addr_with_opts(
                *address,
                iroh::endpoint::BindOpts::default().set_is_required(address.is_ipv4()),
            )
            .map_err(io::Error::other)?;
    }
    builder.bind().await.map_err(io::Error::other)
}

/// Starts an endpoint that only dials. iroh keeps whatever tries to connect to
/// it until someone looks, so each is ignored as it comes.
async fn bind_dialler(key: SecretKey, relays: Vec<RelayUrl>) -> io::Result<Endpoint> {
    let endpoint = bind(key, relays, &[], Vec::new()).await?;
    let accepting = endpoint.clone();
    tokio::spawn(async move {
        while let Some(incoming) = accepting.accept().await {
            incoming.ignore();
        }
    });
    Ok(endpoint)
}

fn read_key(path: &Path) -> io::Result<SecretKey> {
    let bytes = crate::files::read(path)?;
    let bytes: [u8; 32] = bytes.as_slice().try_into().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a key", path.display()),
        )
    })?;
    Ok(SecretKey::from_bytes(&bytes))
}

fn relays(urls: &[String]) -> io::Result<Vec<RelayUrl>> {
    urls.iter()
        .map(|url| {
            url.parse().map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{url} is not a relay's address: {error}"),
                )
            })
        })
        .collect()
}

fn peer_id(id: EndpointId) -> PeerId {
    PeerId::new(*id.as_bytes())
}

/// Whether the person has links on, which they are not until someone turns
/// them on. Settings that cannot be read turn nothing on.
fn switched_on(settings: &Path) -> bool {
    std::fs::read_to_string(settings)
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|settings| settings.get(crate::SETTING)?.as_bool())
        .unwrap_or(false)
}

/// Reaches `peer`, or says why its side ended the connection, if it did.
async fn dial(
    endpoint: &Endpoint,
    peer: EndpointId,
    relays: &[RelayUrl],
    addresses: &[SocketAddr],
    alpn: &[u8],
) -> Result<Connection, Option<ConnectionError>> {
    let routes = relays
        .iter()
        .cloned()
        .map(TransportAddr::Relay)
        .chain(addresses.iter().copied().map(TransportAddr::Ip));
    let dialled = tokio::time::timeout(
        DIAL_TIMEOUT,
        endpoint.connect(EndpointAddr::from_parts(peer, routes), alpn),
    )
    .await;
    match dialled {
        Ok(Ok(connection)) => Ok(connection),
        Ok(Err(
            ConnectError::Connection { source, .. }
            | ConnectError::Connecting {
                source: ConnectingError::ConnectionError { source, .. },
                ..
            },
        )) => Err(Some(source)),
        Ok(Err(_)) | Err(_) => Err(None),
    }
}

/// Which end to look at when nothing answered.
fn silence(addresses: &[SocketAddr]) -> Failure {
    // Connecting a UDP socket sends nothing: the system only looks for a
    // route. The first two addresses are reserved for documentation, and any
    // computer with a way out has a route to one of them.
    let routed = |address: SocketAddr| {
        let any: SocketAddr = if address.is_ipv4() {
            ([0; 4], 0).into()
        } else {
            ([0; 16], 0).into()
        };
        UdpSocket::bind(any).is_ok_and(|socket| socket.connect(address).is_ok())
    };
    let outside = [
        SocketAddr::from(([192, 0, 2, 1], 9)),
        SocketAddr::from(([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1], 9)),
    ];
    if outside.iter().chain(addresses).copied().any(routed) {
        Failure::NoAnswer
    } else {
        Failure::Offline
    }
}

/// How long this computer has slept since it started. The clock that timers
/// run on stands still in a sleep, so without this a connection the other
/// computer has long forgotten would be waited on after waking.
fn asleep() -> Duration {
    let read = |clock| {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `time` is a valid timespec for the call to fill.
        unsafe { libc::clock_gettime(clock, &mut time) };
        Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
    };
    #[cfg(target_os = "linux")]
    let (always, awake) = (libc::CLOCK_BOOTTIME, libc::CLOCK_MONOTONIC);
    #[cfg(target_os = "macos")]
    let (always, awake) = (libc::CLOCK_MONOTONIC, libc::CLOCK_UPTIME_RAW);
    read(always).saturating_sub(read(awake))
}

/// Notices sleeps, looked at every second or so.
struct Sleep(Duration);

#[derive(Debug, PartialEq, Eq)]
enum Woke {
    /// It has not slept since the last look.
    No,
    /// Connections may still be known to the other computer.
    Briefly,
    /// They are not.
    Forgotten,
}

impl Sleep {
    fn new() -> Self {
        Self(asleep())
    }

    fn look(&mut self) -> Woke {
        self.looked(asleep())
    }

    fn looked(&mut self, now: Duration) -> Woke {
        let slept = now.saturating_sub(self.0);
        self.0 = now;
        if slept >= FORGOTTEN {
            Woke::Forgotten
        } else if slept >= Duration::from_secs(1) {
            Woke::Briefly
        } else {
            Woke::No
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sleep_the_other_side_outwaited_forgets_the_connection() {
        let mut sleep = Sleep(Duration::from_secs(100));
        assert_eq!(sleep.looked(Duration::from_millis(100_001)), Woke::No);
        assert_eq!(sleep.looked(Duration::from_secs(105)), Woke::Briefly);
        assert_eq!(sleep.looked(Duration::from_secs(135)), Woke::Forgotten);
        assert_eq!(sleep.looked(Duration::from_secs(135)), Woke::No);
    }

    #[test]
    fn links_are_off_unless_the_settings_say_otherwise() {
        let directory = tempfile::tempdir().unwrap();
        let settings = directory.path().join("settings.toml");
        assert!(!switched_on(&settings));
        for (text, on) in [
            ("", false),
            ("computer_links = true", true),
            ("computer_links = false", false),
            ("computer_links = \"true\"", false),
            ("computer_links = true\nbroken", false),
            ("[other]\ncomputer_links = true", false),
        ] {
            std::fs::write(&settings, text).unwrap();
            assert_eq!(switched_on(&settings), on, "{text}");
        }
    }

    #[test]
    fn an_address_that_is_routed_is_not_taken_for_being_offline() {
        let local = ([127, 0, 0, 1], 9).into();
        assert_eq!(silence(&[local]), Failure::NoAnswer);
    }
}
