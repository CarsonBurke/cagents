//! Carries SSH to a host's own sshd over an iroh connection.
//!
//! The host runs [`serve`], which forwards each stream of an allowed peer to
//! its loopback sshd. The other side runs [`dial`] as an OpenSSH
//! `ProxyCommand`. sshd still authenticates the person and applies forced
//! commands and `restrict`; the endpoint key only decides who may reach it.
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayConfig, RelayMap, RelayMode, RelayUrl, SecretKey,
    TransportAddr,
    endpoint::{Connection, presets},
};
use std::{
    collections::HashSet,
    fmt, fs,
    io::{self, Read, Write},
    net::SocketAddr,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
};

pub const ALPN: &[u8] = b"cagents-ssh/0";
/// The peer is not on this host's list.
pub const NOT_ALLOWED: u32 = 1;
/// The host's sshd did not accept a connection.
pub const NO_SSHD: u32 = 2;
/// What OpenSSH allows a connection by default here, so a dial that cannot
/// succeed reports why before ssh gives up on it.
const DIAL_TIMEOUT: Duration = Duration::from_secs(12);
/// iroh ends a connection that hears nothing for this long. After a sleep
/// at least this long, the peer has forgotten the connection.
const PEER_IDLE: Duration = Duration::from_secs(30);

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// One line for the person, as ssh relays a `ProxyCommand`'s stderr.
#[derive(Debug)]
pub struct Error(String);
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Error {}
impl Error {
    pub fn new(context: impl fmt::Display) -> Self {
        Self(context.to_string())
    }
    fn because(context: &str, cause: impl fmt::Display) -> Self {
        Self(format!("{context}: {cause}"))
    }
}

/// How an endpoint may reach the network. The default finds no relay, looks
/// up nothing and publishes nothing.
#[derive(Clone, Debug, Default)]
pub struct Network {
    pub relays: Vec<RelayUrl>,
    /// Local addresses to bind instead of every interface.
    pub bind: Vec<SocketAddr>,
    /// Send nothing except through a relay.
    pub relay_only: bool,
}

pub async fn bind(key: SecretKey, network: &Network, alpns: Vec<Vec<u8>>) -> Result<Endpoint> {
    let relay = if network.relays.is_empty() {
        RelayMode::Disabled
    } else {
        RelayMode::Custom(RelayMap::from_iter(
            network.relays.iter().cloned().map(RelayConfig::from),
        ))
    };
    let mut builder = Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .alpns(alpns)
        .relay_mode(relay);
    if network.relay_only || !network.bind.is_empty() {
        builder = builder.clear_ip_transports();
    }
    if !network.relay_only {
        for address in &network.bind {
            builder = builder
                .bind_addr(*address)
                .map_err(|error| Error::because("cannot bind", error))?;
        }
    }
    builder
        .bind()
        .await
        .map_err(|error| Error::because("cannot start the endpoint", error))
}

/// Forward every stream of an `allowed` peer to `sshd` until the endpoint
/// closes.
pub async fn serve(endpoint: Endpoint, allowed: HashSet<EndpointId>, sshd: SocketAddr) {
    let allowed = Arc::new(allowed);
    while let Some(incoming) = endpoint.accept().await {
        let allowed = allowed.clone();
        tokio::spawn(async move {
            // The handshake proves the peer's id, so nothing it sends is read
            // before the list is consulted.
            let Ok(connection) = incoming.await else {
                return;
            };
            let peer = connection.remote_id();
            if !allowed.contains(&peer) {
                eprintln!("refused {}", peer.fmt_short());
                connection.close(NOT_ALLOWED.into(), b"not paired");
                return;
            }
            eprintln!("accepted {}", peer.fmt_short());
            serve_peer(&connection, sshd).await;
            eprintln!("ended {}: {}", peer.fmt_short(), connection.closed().await);
        });
    }
}

async fn serve_peer(connection: &Connection, sshd: SocketAddr) {
    while let Ok((send, receive)) = connection.accept_bi().await {
        let connection = connection.clone();
        tokio::spawn(async move {
            match TcpStream::connect(sshd).await {
                Ok(stream) => {
                    let _ = stream.set_nodelay(true);
                    let (read, write) = stream.into_split();
                    splice(read, send, receive, write).await;
                }
                Err(_) => connection.close(NO_SSHD.into(), b"no sshd"),
            }
        });
    }
}

/// Copy both ways. The far side ending its output ends the splice, as a
/// closed TCP connection to sshd would; ending input only half-closes.
async fn splice(
    mut near_read: impl AsyncRead + Unpin + Send + 'static,
    mut far_write: impl AsyncWrite + Unpin + Send + 'static,
    mut far_read: impl AsyncRead + Unpin,
    mut near_write: impl AsyncWrite + Unpin,
) {
    let outward = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut near_read, &mut far_write).await;
        let _ = far_write.shutdown().await;
    });
    let _ = tokio::io::copy(&mut far_read, &mut near_write).await;
    let _ = near_write.shutdown().await;
    // The near side may still owe the far one its last bytes, but a person
    // holding an idle stdin open must not hold a finished session.
    let _ = tokio::time::timeout(Duration::from_millis(200), outward).await;
}

pub struct Dial {
    pub peer: EndpointId,
    pub addresses: Vec<SocketAddr>,
    /// Report the path in use whenever it changes.
    pub verbose: bool,
}

/// Carry `input` and `output` to the peer's sshd over one stream.
pub async fn dial(
    endpoint: &Endpoint,
    network: &Network,
    dial: Dial,
    input: impl AsyncRead + Unpin + Send + 'static,
    output: impl AsyncWrite + Unpin,
) -> Result<()> {
    let routes = network
        .relays
        .iter()
        .cloned()
        .map(TransportAddr::Relay)
        .chain(dial.addresses.iter().copied().map(TransportAddr::Ip));
    let address = EndpointAddr::from_parts(dial.peer, routes);
    let connection = tokio::time::timeout(DIAL_TIMEOUT, endpoint.connect(address, ALPN))
        .await
        .map_err(|_| Error::new("Connection timed out"))?
        .map_err(|error| Error::because("cannot reach the computer", error))?;
    if dial.verbose {
        tokio::spawn(report_paths(connection.clone()));
    }
    let (send, receive) = connection
        .open_bi()
        .await
        .map_err(|error| Error::because("cannot reach the computer", error))?;
    tokio::select! {
        () = splice(input, send, receive, output) => {}
        slept = overslept(endpoint) => {
            connection.close(0u32.into(), b"slept");
            return Err(Error::new(format!(
                "Connection closed after {} s asleep",
                slept.as_secs()
            )));
        }
    }
    match connection.close_reason() {
        Some(reason) => Err(refusal(&reason)),
        None => {
            connection.close(0u32.into(), b"");
            Ok(())
        }
    }
}

fn refusal(reason: &iroh::endpoint::ConnectionError) -> Error {
    use iroh::endpoint::ConnectionError::{ApplicationClosed, TimedOut};
    match reason {
        ApplicationClosed(close) if close.error_code == NOT_ALLOWED.into() => {
            Error::new("the computer has not paired this one")
        }
        ApplicationClosed(close) if close.error_code == NO_SSHD.into() => {
            Error::new("the computer is reachable but its SSH server is not running")
        }
        TimedOut => Error::new("Connection timed out"),
        reason => Error::because("Connection closed", reason),
    }
}

async fn report_paths(connection: Connection) {
    let started = tokio::time::Instant::now();
    let mut last = String::new();
    while connection.close_reason().is_none() {
        let paths = connection.paths();
        let mut now = String::from("no path");
        if let Some(path) = paths.iter().find(|path| path.is_selected()) {
            now = format!("{:?}", path.remote_addr());
            if now != last {
                eprintln!(
                    "path at {:.1} s: {now} rtt {:.1} ms",
                    started.elapsed().as_secs_f32(),
                    path.rtt().as_secs_f64() * 1e3
                );
            }
        } else if now != last {
            eprintln!("path at {:.1} s: {now}", started.elapsed().as_secs_f32());
        }
        last = now;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Resolves once this computer slept through the peer's idle timeout; a
/// shorter sleep only asks iroh to look at the network again. The monotonic
/// clock iroh's own timers use stands still during a sleep, so it would go on
/// waiting on a connection its peer has forgotten.
async fn overslept(endpoint: &Endpoint) -> Duration {
    let mut before = asleep();
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let now = asleep();
        let slept = now.saturating_sub(before);
        before = now;
        if slept >= PEER_IDLE {
            return slept;
        }
        if slept >= Duration::from_secs(1) {
            endpoint.network_change().await;
        }
    }
}

/// How long this computer has slept since it started.
#[cfg(target_os = "linux")]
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
    read(libc::CLOCK_BOOTTIME).saturating_sub(read(libc::CLOCK_MONOTONIC))
}
#[cfg(not(target_os = "linux"))]
fn asleep() -> Duration {
    Duration::ZERO
}

/// Create a key file only this user can read, and return its public id.
pub fn create_key(path: &Path) -> Result<EndpointId> {
    let key = SecretKey::generate();
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|error| Error::because("cannot create the key", error))?;
    file.write_all(&key.to_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|error| Error::because("cannot write the key", error))?;
    Ok(key.public())
}

pub fn read_key(path: &Path) -> Result<SecretKey> {
    let read = || -> io::Result<SecretKey> {
        let mut file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)?;
        let metadata = file.metadata()?;
        // SAFETY: geteuid has no preconditions.
        let owned = metadata.uid() == unsafe { libc::geteuid() };
        if !metadata.is_file() || !owned || metadata.mode() & 0o077 != 0 {
            return Err(io::Error::other("only its owner may have access to it"));
        }
        let mut bytes = [0; 32];
        file.read_exact(&mut bytes)?;
        Ok(SecretKey::from_bytes(&bytes))
    };
    read().map_err(|error| Error::because("cannot read the key", error))
}

/// A relay that admits only `allowed` endpoints, over plain HTTP.
#[cfg(feature = "relay")]
pub async fn relay(
    listen: SocketAddr,
    allowed: HashSet<EndpointId>,
) -> Result<iroh_relay::server::Server> {
    use iroh_relay::server::{
        Access, AccessControl, ClientRequest, RelayConfig, Server, ServerConfig,
    };
    #[derive(Debug)]
    struct Allowed(HashSet<EndpointId>);
    impl AccessControl for Allowed {
        async fn on_connect(&self, request: &ClientRequest) -> Access {
            if self.0.contains(&request.endpoint_id()) {
                Access::Allow
            } else {
                Access::Deny { reason: None }
            }
        }
    }
    let mut config = ServerConfig::default();
    let mut relay = RelayConfig::new(listen);
    relay.access = Arc::new(Allowed(allowed));
    config.relay = Some(relay);
    Server::spawn(config)
        .await
        .map_err(|error| Error::because("cannot start the relay", error))
}
