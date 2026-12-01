//! The endpoint's listener: bound on the first mint, then kept for the
//! daemon's lifetime, so every URL a daemon mints names the same port.

use std::{
    net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use tungstenite::protocol::WebSocketConfig;

use super::endpoint::{self, Grant, Tokens};
use crate::agent_execution::Lineage;

/// Admitted connections served at once. Each holds a thread.
const CONNECTIONS: usize = 32;

/// Handshakes under way at once, apart from admitted connections, so
/// connections that never present a token can't keep agents' out.
const HANDSHAKES: usize = 16;

/// How long a client has to complete its handshake, however slowly it
/// sends it.
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(5);

/// The largest CDP message either side may send: a full-page screenshot of
/// a large page is tens of megabytes of base64.
pub(super) const MESSAGE_LIMIT: usize = 64 << 20;

/// What serves an admitted connection.
pub(in crate::host) type Serve =
    Arc<dyn Fn(Grant, tungstenite::WebSocket<TcpStream>) + Send + Sync>;

pub(in crate::host) struct Service {
    state: Mutex<State>,
    handshaking: AtomicUsize,
    serving: AtomicUsize,
    serve: Serve,
}

#[derive(Default)]
struct State {
    tokens: Tokens,
    port: Option<u16>,
}

impl Service {
    pub(in crate::host) fn new(serve: Serve) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            handshaking: AtomicUsize::new(0),
            serving: AtomicUsize::new(0),
            serve,
        })
    }

    /// A URL admitting one connection for `grant`, binding the listener
    /// first if this daemon has not yet.
    pub(in crate::host) fn mint(self: &Arc<Self>, grant: Grant) -> Result<String, String> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let port = match state.port {
            Some(port) => port,
            None => {
                let port = self.listen()?;
                state.port = Some(port);
                port
            }
        };
        let token = state.tokens.mint(grant, Instant::now())?;
        Ok(endpoint::url(port, token))
    }

    /// Expires the unspent URLs of a lineage that ended.
    pub(in crate::host) fn revoke(&self, lineage: Lineage) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .tokens
            .revoke(lineage);
    }

    /// The lineages holding URLs not yet spent.
    pub(in crate::host) fn lineages(&self) -> Vec<Lineage> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .tokens
            .lineages()
    }

    fn listen(self: &Arc<Self>) -> Result<u16, String> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|error| {
            format!("listen on a loopback port for browser connections: {error}")
        })?;
        let port = listener
            .local_addr()
            .map_err(|error| format!("read the browser endpoint's port: {error}"))?
            .port();
        let service = Arc::downgrade(self);
        thread::Builder::new()
            .name("browser-cdp-accept".into())
            .spawn(move || accept(listener, port, service))
            .map_err(|error| format!("start the browser endpoint: {error}"))?;
        Ok(port)
    }

    fn redeem(&self, token: endpoint::Token) -> Option<Grant> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .tokens
            .redeem(token, Instant::now())
    }
}

/// Accepts connections until the daemon drops the service.
fn accept(listener: TcpListener, port: u16, service: Weak<Service>) {
    for stream in listener.incoming() {
        let Some(service) = service.upgrade() else {
            return;
        };
        let Ok(stream) = stream else {
            continue;
        };
        // Other users on the machine reach the port too: they take no
        // handshake, so they can neither try tokens nor crowd agents out.
        if !from_this_user(&stream) {
            continue;
        }
        if service.handshaking.fetch_add(1, Ordering::AcqRel) >= HANDSHAKES {
            service.handshaking.fetch_sub(1, Ordering::AcqRel);
            continue;
        }
        let spawned = thread::Builder::new().name("browser-cdp".into()).spawn({
            let service = service.clone();
            move || {
                let admitted = handshake(&service, stream, port);
                service.handshaking.fetch_sub(1, Ordering::AcqRel);
                let Some((grant, mut socket)) = admitted else {
                    return;
                };
                if service.serving.fetch_add(1, Ordering::AcqRel) >= CONNECTIONS {
                    let _ = socket.close(Some(tungstenite::protocol::CloseFrame {
                        code: tungstenite::protocol::frame::coding::CloseCode::Again,
                        reason: "Too many agents are driving browser panes; try again later".into(),
                    }));
                    let _ = socket.flush();
                } else {
                    (service.serve)(grant, socket);
                }
                service.serving.fetch_sub(1, Ordering::AcqRel);
            }
        });
        if spawned.is_err() {
            service.handshaking.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Whether the connection's other end is a socket of the daemon's own user,
/// as the kernel's table of TCP sockets says.
fn from_this_user(stream: &TcpStream) -> bool {
    let (Ok(SocketAddr::V4(client)), Ok(SocketAddr::V4(server))) =
        (stream.peer_addr(), stream.local_addr())
    else {
        return false;
    };
    let table = match std::fs::read_to_string("/proc/net/tcp") {
        Ok(table) => table,
        Err(error) => {
            tracing::warn!(%error, "could not read whose a browser connection is; refusing it");
            return false;
        }
    };
    // SAFETY: geteuid has no preconditions and cannot fail.
    let user = unsafe { libc::geteuid() };
    let owner = owner(&table, client, server);
    if owner != Some(user) {
        tracing::debug!(?owner, %client, "refused a browser connection from another user");
    }
    owner == Some(user)
}

/// The user owning the socket at `local` connected to `remote`, in the
/// format of `/proc/net/tcp`: each address the bytes of its IPv4 address,
/// read as a native-endian integer, in hex, then a colon and its port.
fn owner(table: &str, local: SocketAddrV4, remote: SocketAddrV4) -> Option<u32> {
    let address = |field: &str| {
        let (ip, port) = field.split_once(':')?;
        let ip = u32::from_str_radix(ip, 16).ok()?;
        let port = u16::from_str_radix(port, 16).ok()?;
        Some(SocketAddrV4::new(Ipv4Addr::from(ip.to_ne_bytes()), port))
    };
    table.lines().skip(1).find_map(|row| {
        let fields: Vec<&str> = row.split_whitespace().collect();
        let (from, to, uid) = (fields.get(1)?, fields.get(2)?, fields.get(7)?);
        (address(from)? == local && address(to)? == remote)
            .then(|| uid.parse().ok())
            .flatten()
    })
}

fn config() -> WebSocketConfig {
    let mut config = WebSocketConfig::default();
    config.max_message_size = Some(MESSAGE_LIMIT);
    config.max_frame_size = Some(MESSAGE_LIMIT);
    config.max_write_buffer_size = 2 * MESSAGE_LIMIT;
    config
}

/// The grant and socket of a connection whose handshake presented a token.
fn handshake(
    service: &Service,
    stream: TcpStream,
    port: u16,
) -> Option<(Grant, tungstenite::WebSocket<TcpStream>)> {
    let deadline = Some(HANDSHAKE_DEADLINE);
    if stream.set_read_timeout(deadline).is_err() || stream.set_write_timeout(deadline).is_err() {
        return None;
    }
    // A read's timeout restarts with each byte, so a client sending one at a
    // time would hold its place in the handshakes indefinitely: the socket is
    // shut down once the deadline passes instead.
    let watched = stream.try_clone().ok()?;
    let (finished, waiting) = mpsc::channel::<()>();
    thread::Builder::new()
        .name("browser-cdp-deadline".into())
        .spawn(move || {
            if waiting.recv_timeout(HANDSHAKE_DEADLINE) == Err(mpsc::RecvTimeoutError::Timeout) {
                let _ = watched.shutdown(Shutdown::Both);
            }
        })
        .ok()?;
    let mut admitted = None;
    let callback = endpoint::callback(port, |token| service.redeem(token), &mut admitted);
    let socket = tungstenite::accept_hdr_with_config(stream, callback, Some(config()));
    drop(finished);
    let socket = socket.ok()?;
    let grant = admitted?;
    socket.get_ref().set_read_timeout(None).ok()?;
    socket.get_ref().set_write_timeout(None).ok()?;
    Some((grant, socket))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use tungstenite::{Message, client::IntoClientRequest};

    fn echo() -> (Arc<Service>, mpsc::Receiver<Grant>) {
        let (sender, grants) = mpsc::channel();
        let sender = Mutex::new(sender);
        let service = Service::new(Arc::new(move |grant, mut socket| {
            sender.lock().unwrap().send(grant).unwrap();
            while let Ok(message) = socket.read() {
                if message.is_text() && socket.send(message).is_err() {
                    return;
                }
            }
        }));
        (service, grants)
    }

    fn connect(url: &str) -> Result<tungstenite::WebSocket<TcpStream>, tungstenite::Error> {
        let request = url.into_client_request().unwrap();
        let address = format!(
            "{}:{}",
            request.uri().host().unwrap(),
            request.uri().port_u16().unwrap()
        );
        let stream = TcpStream::connect(address).unwrap();
        tungstenite::client(request, stream)
            .map(|(socket, _)| socket)
            .map_err(|error| match error {
                tungstenite::HandshakeError::Failure(error) => error,
                tungstenite::HandshakeError::Interrupted(_) => unreachable!("blocking"),
            })
    }

    #[test]
    fn a_minted_url_connects_once_on_one_port() {
        let (service, grants) = echo();
        let first = service.mint(Grant::Person).unwrap();
        let second = service.mint(Grant::Person).unwrap();
        let port = |url: &str| url.split(['/', ':']).nth(4).unwrap().to_owned();
        assert_eq!(port(&first), port(&second));

        let mut socket = connect(&first).unwrap();
        assert_eq!(
            grants.recv_timeout(Duration::from_secs(5)).unwrap(),
            Grant::Person
        );
        socket.send(Message::text("{\"id\":1}")).unwrap();
        assert_eq!(socket.read().unwrap(), Message::text("{\"id\":1}"));

        match connect(&first) {
            Err(tungstenite::Error::Http(response)) => {
                assert_eq!(response.status(), 410);
                let body = String::from_utf8(response.body().clone().unwrap()).unwrap();
                assert_eq!(body, endpoint::SPENT);
            }
            other => panic!("a spent URL connected: {:?}", other.map(|_| ())),
        }
        assert!(connect(&second).is_ok());
    }

    #[test]
    fn a_page_cannot_connect_and_its_attempt_spends_nothing() {
        let (service, grants) = echo();
        let url = service.mint(Grant::Person).unwrap();
        let mut request = url.as_str().into_client_request().unwrap();
        request
            .headers_mut()
            .insert("origin", "https://example.com".parse().unwrap());
        let address = format!("127.0.0.1:{}", request.uri().port_u16().unwrap());
        let refused = tungstenite::client(request, TcpStream::connect(address).unwrap());
        assert!(matches!(
            refused,
            Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(ref response)))
                if response.status() == 403
        ));
        assert!(grants.try_recv().is_err());
        assert!(connect(&url).is_ok());
    }

    /// A client sending its handshake a byte at a time is cut off at the
    /// deadline, so a few can't keep every agent out.
    #[test]
    fn a_handshake_sent_slowly_ends_at_its_deadline() {
        use std::io::{Read, Write};
        let (service, _) = echo();
        let url = service.mint(Grant::Person).unwrap();
        let port = url.split(['/', ':']).nth(4).unwrap().to_owned();
        let mut slow = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
        slow.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let started = Instant::now();
        let closed = loop {
            assert!(
                started.elapsed() < HANDSHAKE_DEADLINE + Duration::from_secs(3),
                "the slow handshake was not cut off"
            );
            if slow.write_all(b"G").is_err() {
                break started.elapsed();
            }
            match slow.read(&mut [0; 1]) {
                Ok(0) => break started.elapsed(),
                Ok(_) => panic!("the endpoint answered a partial request"),
                Err(_) => {}
            }
        };
        assert!(closed >= HANDSHAKE_DEADLINE - Duration::from_millis(100));
        assert!(connect(&url).is_ok(), "the URL was not spent");
    }

    #[test]
    fn a_connection_is_known_by_the_user_owning_its_other_end() {
        let ne = |ip: [u8; 4]| format!("{:08X}", u32::from_ne_bytes(ip));
        let loopback = ne([127, 0, 0, 1]);
        let table = format!(
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
             0: {loopback}:9C40 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 1 1\n\
             1: {loopback}:D431 {loopback}:9C40 01 00000000:00000000 00:00000000 00000000  1001        0 2 1\n\
             2: {loopback}:D432 {loopback}:9C40 01 00000000:00000000 00:00000000 00000000  1000        0 3 1\n"
        );
        let server = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0x9C40);
        let client = |port| SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        assert_eq!(owner(&table, client(0xD431), server), Some(1001));
        assert_eq!(owner(&table, client(0xD432), server), Some(1000));
        assert_eq!(owner(&table, client(0xD433), server), None);
    }

    #[test]
    fn the_daemons_own_user_is_recognised_on_a_real_connection() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        assert!(from_this_user(&accepted));
    }
}
