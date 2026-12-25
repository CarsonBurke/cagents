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
    /// Grants redeemed from `tokens` whose connection thread has not yet
    /// finished. Tracking them under the same mutex as `tokens` keeps
    /// `pending_grants()` continuous across the redeem -> `add_client` window.
    in_flight: std::collections::HashMap<Grant, usize>,
    port: Option<u16>,
}

/// Keeps a redeemed grant in `State::in_flight` until its connection finishes
/// or its handshake fails.
struct InFlightGrant {
    service: Arc<Service>,
    grant: Grant,
}

impl Drop for InFlightGrant {
    fn drop(&mut self) {
        let mut state = self.service.state.lock().unwrap_or_else(|p| p.into_inner());
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            state.in_flight.entry(self.grant)
        {
            if *entry.get() <= 1 {
                entry.remove();
            } else {
                *entry.get_mut() -= 1;
            }
        }
    }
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

    /// Grants with an unspent token or an in-flight connection thread.
    pub(in crate::host) fn pending_grants(&self) -> std::collections::HashSet<Grant> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut grants = state.tokens.unspent_grants(Instant::now());
        grants.extend(state.in_flight.keys().copied());
        grants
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

    fn redeem(self: &Arc<Self>, token: endpoint::Token) -> Option<(Grant, InFlightGrant)> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let grant = state.tokens.redeem(token, Instant::now())?;
        *state.in_flight.entry(grant).or_default() += 1;
        Some((
            grant,
            InFlightGrant {
                service: Arc::clone(self),
                grant,
            },
        ))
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
                let Some((grant, mut socket, _in_flight)) = admitted else {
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
/// as the kernel says when asked about that one socket.
fn from_this_user(stream: &TcpStream) -> bool {
    let (Ok(SocketAddr::V4(client)), Ok(SocketAddr::V4(server))) =
        (stream.peer_addr(), stream.local_addr())
    else {
        return false;
    };
    // SAFETY: geteuid has no preconditions and cannot fail.
    let user = unsafe { libc::geteuid() };
    // Without the kernel's socket diagnostics, its table of every socket.
    let owner = socket_owner(client, server).or_else(|error| {
        tracing::debug!(%error, "asked /proc/net/tcp whose a browser connection is");
        std::fs::read_to_string("/proc/net/tcp").map(|table| owner(&table, client, server))
    });
    match owner {
        Ok(Some(owner)) if owner == user => true,
        owner => {
            tracing::debug!(?owner, %client, "refused a browser connection from another user");
            false
        }
    }
}

/// The user owning the TCP socket at `local` connected to `remote`, by a
/// `sock_diag` query for that socket alone: its cost doesn't grow with the
/// machine's other sockets, so connections a user floods the port with cost
/// little each.
#[cfg(target_os = "linux")]
fn socket_owner(local: SocketAddrV4, remote: SocketAddrV4) -> std::io::Result<Option<u32>> {
    use std::{
        io::Error,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
        sync::atomic::AtomicBool,
    };
    const SOCK_DIAG_BY_FAMILY: u16 = 20;
    const NLMSG_ERROR: u16 = 2;
    const HEADER: usize = 16;
    /// Where `idiag_uid` is in an `inet_diag_msg`.
    const UID: usize = 64;
    // SAFETY: socket takes no pointers; its result is checked before use.
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            libc::NETLINK_SOCK_DIAG,
        )
    };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: fd is a socket just opened and owned by nothing else.
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    let timeout = libc::timeval {
        tv_sec: 1,
        tv_usec: 0,
    };
    // SAFETY: the option points at a timeval of the size given.
    unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&raw const timeout).cast(),
            size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
    // An nlmsghdr, then an inet_diag_req_v2 naming the one socket.
    let mut request = Vec::with_capacity(HEADER + 56);
    request.extend_from_slice(&72u32.to_ne_bytes());
    request.extend_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
    request.extend_from_slice(&(libc::NLM_F_REQUEST as u16).to_ne_bytes());
    request.extend_from_slice(&[0; 8]);
    request.extend_from_slice(&[libc::AF_INET as u8, libc::IPPROTO_TCP as u8, 0, 0]);
    request.extend_from_slice(&u32::MAX.to_ne_bytes());
    request.extend_from_slice(&local.port().to_be_bytes());
    request.extend_from_slice(&remote.port().to_be_bytes());
    for address in [local.ip(), remote.ip()] {
        request.extend_from_slice(&address.octets());
        request.extend_from_slice(&[0; 12]);
    }
    request.extend_from_slice(&0u32.to_ne_bytes());
    // INET_DIAG_NOCOOKIE: found by its addresses, not a cookie.
    request.extend_from_slice(&[0xFF; 8]);
    // SAFETY: the buffer is valid for its length.
    let sent = unsafe {
        libc::send(
            socket.as_raw_fd(),
            request.as_ptr().cast(),
            request.len(),
            0,
        )
    };
    if sent < 0 {
        return Err(Error::last_os_error());
    }
    let mut answer = [0u8; 512];
    // SAFETY: the buffer is valid for its length.
    let received = unsafe {
        libc::recv(
            socket.as_raw_fd(),
            answer.as_mut_ptr().cast(),
            answer.len(),
            0,
        )
    };
    let Ok(received) = usize::try_from(received) else {
        return Err(Error::last_os_error());
    };
    let field = |at: usize| {
        answer[..received]
            .get(at..at + 4)
            .map(|bytes| u32::from_ne_bytes(bytes.try_into().unwrap()))
    };
    let kind = answer[..received]
        .get(4..6)
        .map(|bytes| u16::from_ne_bytes(bytes.try_into().unwrap()));
    // Whether a query has found a socket: the kernel answers one it can't
    // look for, without its TCP diagnostics, as it does one that isn't there.
    static FOUND_ONE: AtomicBool = AtomicBool::new(false);
    match kind {
        Some(SOCK_DIAG_BY_FAMILY) => {
            FOUND_ONE.store(true, Ordering::Relaxed);
            Ok(field(HEADER + UID))
        }
        Some(NLMSG_ERROR) => {
            let error = field(HEADER).map_or(0, |error| -(error as i32));
            if error == libc::ENOENT && FOUND_ONE.load(Ordering::Relaxed) {
                // No such socket: its client went away.
                Ok(None)
            } else {
                Err(Error::from_raw_os_error(error))
            }
        }
        _ => Err(Error::other("an unexpected sock_diag answer")),
    }
}

/// Only Linux has socket diagnostics. Elsewhere no connection's owner is
/// known, so none is admitted.
#[cfg(not(target_os = "linux"))]
fn socket_owner(_local: SocketAddrV4, _remote: SocketAddrV4) -> std::io::Result<Option<u32>> {
    Err(std::io::ErrorKind::Unsupported.into())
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
    service: &Arc<Service>,
    stream: TcpStream,
    port: u16,
) -> Option<(Grant, tungstenite::WebSocket<TcpStream>, InFlightGrant)> {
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
    let mut in_flight = None;
    let callback = endpoint::callback(
        port,
        |token| {
            let (grant, guard) = service.redeem(token)?;
            in_flight = Some(guard);
            Some(grant)
        },
        &mut admitted,
    );
    let socket = tungstenite::accept_hdr_with_config(stream, callback, Some(config()));
    drop(finished);
    let socket = socket
        .inspect_err(|error| tracing::debug!(%error, "refused a browser connection's handshake"))
        .ok()?;
    let grant = admitted?;
    let in_flight = in_flight?;
    socket.get_ref().set_read_timeout(None).ok()?;
    socket.get_ref().set_write_timeout(None).ok()?;
    Some((grant, socket, in_flight))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::sync::mpsc;
    #[cfg(target_os = "linux")]
    use tungstenite::{Message, client::IntoClientRequest};

    #[cfg(target_os = "linux")]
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

    #[cfg(target_os = "linux")]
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

    #[cfg(target_os = "linux")]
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

    #[cfg(target_os = "linux")]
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
    #[cfg(target_os = "linux")]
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

    /// Sends a handshake for `url` with `key` and answers the response head,
    /// or `None` when the endpoint closed the connection without one.
    #[cfg(target_os = "linux")]
    fn raw_handshake(url: &str, key: &str) -> Option<String> {
        use std::io::{Read, Write};
        let request = url.into_client_request().unwrap();
        let port = request.uri().port_u16().unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(
            stream,
            "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n",
            request.uri().path()
        )
        .unwrap();
        let mut head = Vec::new();
        let mut byte = [0];
        while !head.ends_with(b"\r\n\r\n") {
            match stream.read(&mut byte) {
                Ok(0) | Err(_) => break,
                Ok(_) => head.push(byte[0]),
            }
        }
        (!head.is_empty()).then(|| String::from_utf8(head).unwrap())
    }

    /// RFC 6455's own handshake example (section 1.3) is answered with its
    /// published accept key, which tungstenite derives with SHA-1.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_rfc_6455_example_handshake_gets_its_published_accept_key() {
        let (service, grants) = echo();
        let url = service.mint(Grant::Person).unwrap();
        let head = raw_handshake(&url, "dGhlIHNhbXBsZSBub25jZQ==").unwrap();
        assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
        let accept = head.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("sec-websocket-accept")
                .then(|| value.trim())
        });
        assert_eq!(accept, Some("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));
        assert_eq!(
            grants.recv_timeout(Duration::from_secs(5)).unwrap(),
            Grant::Person
        );
    }

    /// A key that isn't 16 base64-encoded bytes breaks RFC 6455, so the
    /// handshake is refused before its token is looked at.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_handshake_with_a_malformed_key_is_refused_without_spending_its_url() {
        let (service, grants) = echo();
        let url = service.mint(Grant::Person).unwrap();
        for key in ["", "dGhlIHNhbXBsZSBub25jZQ!!", "AAAAAAAAAAAAAAAAAAAAAAAA"] {
            let head = raw_handshake(&url, key);
            assert!(
                head.as_deref().is_none_or(|head| !head.contains(" 101 ")),
                "{key:?} was accepted: {head:?}"
            );
        }
        assert!(grants.try_recv().is_err());
        assert!(connect(&url).is_ok(), "a refused handshake spent the URL");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_socket_that_is_not_there_has_no_owner() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let SocketAddr::V4(server) = listener.local_addr().unwrap() else {
            unreachable!()
        };
        let _client = TcpStream::connect(server).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        let (Ok(SocketAddr::V4(client)), Ok(SocketAddr::V4(local))) =
            (accepted.peer_addr(), accepted.local_addr())
        else {
            unreachable!()
        };
        // Once the kernel has found one, a missing socket has no owner.
        assert!(socket_owner(client, local).unwrap().is_some());
        let nobody = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1);
        assert_eq!(socket_owner(nobody, server).unwrap(), None);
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

    #[cfg(target_os = "linux")]
    #[test]
    fn the_daemons_own_user_is_recognised_on_a_real_connection() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        assert!(from_this_user(&accepted));
        let (Ok(SocketAddr::V4(client)), Ok(SocketAddr::V4(server))) =
            (accepted.peer_addr(), accepted.local_addr())
        else {
            unreachable!()
        };
        // SAFETY: geteuid has no preconditions.
        let user = unsafe { libc::geteuid() };
        assert_eq!(socket_owner(client, server).unwrap(), Some(user));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pending_grants_stays_continuous_from_mint_through_redeem_until_close() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let entered_tx = Mutex::new(entered_tx);
        let release_rx = Mutex::new(release_rx);
        let service = Service::new(Arc::new(move |grant, _socket| {
            entered_tx.lock().unwrap().send(grant).unwrap();
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
        }));

        let grant = Grant::Lineage {
            lineage: Lineage(crate::model::TerminalId::new()),
            session: Some(crate::model::TerminalId::new()),
            approval: Some(uuid::Uuid::new_v4()),
        };
        let url = service.mint(grant).unwrap();
        assert!(
            service.pending_grants().contains(&grant),
            "unspent grant must be in pending_grants immediately after mint"
        );

        let _client = connect(&url).unwrap();
        assert_eq!(
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            grant
        );
        // Token was redeemed during handshake, yet pending_grants must STILL
        // hold the grant while serve() is running (before add_client or close).
        assert!(
            service.pending_grants().contains(&grant),
            "redeemed grant must remain in pending_grants until serve() exits"
        );

        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && service.pending_grants().contains(&grant) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !service.pending_grants().contains(&grant),
            "grant must leave pending_grants once serve() finishes"
        );
    }
}
