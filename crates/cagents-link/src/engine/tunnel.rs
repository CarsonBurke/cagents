//! The one tunnel this computer keeps to another, shared by every SSH
//! connection to it: one endpoint, one QUIC connection and a stream in it for
//! each.
//!
//! It is a process of its own because its users are: every window, the daemon
//! and each `cagents` command run their own SSH. The first to need it starts
//! it ([`super::connect`]), and it ends by itself once nothing has used it for
//! a while.
use super::*;
use crate::link::{ENDPOINT_KEY, Link};
use cagents_os::user_runtime::owned_lock;
use iroh::endpoint::{RecvStream, SendStream};
use std::{path::PathBuf, sync::Arc};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::Mutex,
    task::JoinSet,
    time::Instant,
};

/// How long the other computer has to answer on a connection made before. One
/// whose network went away says nothing at all, and iroh gives up on it only
/// after [`FORGOTTEN`].
const ANSWER: Duration = Duration::from_secs(3);
/// How often to look whether the link still stands.
const RECHECK: Duration = Duration::from_secs(3);

#[derive(Clone, Debug)]
pub struct Options {
    /// The link's directory.
    pub link: PathBuf,
    /// Where SSH connections ask for it.
    pub socket: PathBuf,
    pub settings: PathBuf,
    /// How long it stays after its last SSH connection.
    pub linger: Duration,
}

impl Options {
    /// Held to start a tunnel at the socket, or to take the socket away.
    pub(super) fn lock(&self) -> io::Result<cagents_os::user_runtime::OwnedLock> {
        owned_lock(&self.socket.with_extension("lock"), libc::LOCK_EX)
    }
}

/// What the link's directory held as the tunnel started.
struct Saved {
    link: Link,
    key: SecretKey,
}

impl Saved {
    fn read(options: &Options) -> io::Result<Self> {
        Ok(Self {
            link: Link::read(&options.link)?,
            key: read_key(&options.link.join(ENDPOINT_KEY))?,
        })
    }

    /// Whether the directory still holds the same.
    fn stands(&self, options: &Options) -> bool {
        Self::read(options)
            .is_ok_and(|now| now.link == self.link && now.key.to_bytes() == self.key.to_bytes())
    }
}

struct Tunnel {
    endpoint: Endpoint,
    peer: EndpointId,
    relays: Vec<RelayUrl>,
    addresses: Vec<SocketAddr>,
    latest: Mutex<Latest>,
}

/// What the last dial came to.
#[derive(Default)]
struct Latest {
    connection: Option<Connection>,
    failed: Option<(Instant, Failure)>,
}

/// Carries what connects to `listener`, which is bound to the socket, until
/// nothing has for a while, the link is gone, or this computer slept.
pub async fn run(options: &Options, listener: std::os::unix::net::UnixListener) -> io::Result<()> {
    let saved = Saved::read(options)?;
    let link = &saved.link;
    let relays = relays(&link.relays)?;
    let tunnel = Arc::new(Tunnel {
        endpoint: bind_dialler(saved.key.clone(), relays.clone()).await?,
        peer: EndpointId::from_bytes(link.peer.as_bytes()).map_err(io::Error::other)?,
        relays,
        addresses: link.addresses.clone(),
        latest: Mutex::default(),
    });
    listener.set_nonblocking(true)?;
    let listener = UnixListener::from_std(listener)?;

    let mut sessions = JoinSet::new();
    let mut sleep = Sleep::new();
    let mut used = Instant::now();
    let mut checked = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Kept until the socket is gone, so that the client which found the link
    // replaced starts the next tunnel rather than ask this one again.
    let outdated = loop {
        tokio::select! {
            Ok((client, _)) = listener.accept() => {
                // Pairing again leaves an equal link with another key, and the
                // other computer no longer knows this one.
                if !saved.stands(options) {
                    break Some(client);
                }
                sessions.spawn(tunnel.clone().carry(client));
            }
            Some(_) = sessions.join_next() => used = Instant::now(),
            _ = tick.tick() => {
                match sleep.look() {
                    Woke::No => {}
                    Woke::Briefly => tunnel.endpoint.network_change().await,
                    // Ending it closes every SSH connection in it, which is
                    // what makes each reconnect now rather than find out
                    // later. The next one starts a fresh tunnel.
                    Woke::Forgotten => break None,
                }
                if !sessions.is_empty() {
                    used = Instant::now();
                }
                if used.elapsed() >= options.linger {
                    break None;
                }
                if checked.elapsed() >= RECHECK {
                    checked = Instant::now();
                    if !switched_on(&options.settings) || !saved.stands(options) {
                        break None;
                    }
                }
            }
        }
    };
    // Under the lock, the socket is this tunnel's: another takes its place
    // only once nothing listens. A client that got in just before finds the
    // connection closed and starts the next tunnel.
    {
        let _lock = options.lock()?;
        std::fs::remove_file(&options.socket)?;
        drop(listener);
    }
    drop(outdated);
    sessions.abort_all();
    // Tells the other computer, if it can be told soon.
    let _ = tokio::time::timeout(Duration::from_secs(1), tunnel.endpoint.close()).await;
    Ok(())
}

impl Tunnel {
    /// Tells the client whether it has the SSH server, then carries it.
    async fn carry(self: Arc<Self>, mut client: UnixStream) {
        let opened = self.open().await;
        let reply: Result<(), Failure> = opened.as_ref().map(|_| ()).map_err(|failure| *failure);
        if wire::send(&mut client, &reply).await.is_err() {
            return;
        }
        if let Ok((send, receive)) = opened {
            splice(client, send, receive).await;
        }
    }

    async fn open(&self) -> Result<(SendStream, RecvStream), Failure> {
        let mut silent = None;
        loop {
            let (connection, fresh) = self.connection(silent).await?;
            if let Ok(Ok(opened)) = tokio::time::timeout(ANSWER, greet(&connection)).await {
                return opened.ok_or(Failure::NoSshServer);
            }
            // One made before may have died without a word, so its silence
            // says nothing yet about the computer. What it still carries is
            // left to it: a slow connection may recover.
            let failure = self.why(connection.close_reason());
            if fresh || failure == Failure::Refused {
                return Err(failure);
            }
            silent = Some(connection.stable_id());
        }
    }

    /// A connection other than `silent`, and whether it was made just now.
    async fn connection(&self, silent: Option<usize>) -> Result<(Connection, bool), Failure> {
        let asked = Instant::now();
        // Held while dialling, so that whatever starts together dials once.
        let mut latest = self.latest.lock().await;
        if let Some(connection) = &latest.connection
            && connection.close_reason().is_none()
            && Some(connection.stable_id()) != silent
        {
            return Ok((connection.clone(), false));
        }
        if let Some((when, failure)) = latest.failed
            && when > asked
        {
            return Err(failure);
        }
        latest.connection = None;
        match dial(
            &self.endpoint,
            self.peer,
            &self.relays,
            &self.addresses,
            SSH,
        )
        .await
        {
            Ok(connection) => {
                latest.connection = Some(connection.clone());
                Ok((connection, true))
            }
            Err(reason) => {
                let failure = self.why(reason);
                latest.failed = Some((Instant::now(), failure));
                Err(failure)
            }
        }
    }

    fn why(&self, reason: Option<ConnectionError>) -> Failure {
        match reason {
            Some(ConnectionError::ApplicationClosed(close))
                if close.error_code == NOT_LISTED.into() =>
            {
                Failure::Refused
            }
            _ => silence(&self.addresses),
        }
    }
}

/// What opens a stream: the side that opens one has to speak first.
const HELLO: u8 = 1;
/// The answers.
const CONNECTED: u8 = 0;
const NO_SSH_SERVER: u8 = 1;

/// A stream to the SSH server, or none if no server answered there.
async fn greet(connection: &Connection) -> io::Result<Option<(SendStream, RecvStream)>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut send, mut receive) = connection.open_bi().await?;
    AsyncWriteExt::write_all(&mut send, &[HELLO]).await?;
    match AsyncReadExt::read_u8(&mut receive).await? {
        CONNECTED => Ok(Some((send, receive))),
        NO_SSH_SERVER => Ok(None),
        answer => Err(io::Error::other(format!("unknown answer {answer}"))),
    }
}

/// The other end of [`greet`]: gives the stream the SSH server at `port` on
/// this computer. No other address is ever dialled for the peer.
pub(super) async fn forward(port: u16, mut send: SendStream, mut receive: RecvStream) {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
    };
    let reached = tokio::time::timeout(ANSWER, async {
        if AsyncReadExt::read_u8(&mut receive).await? != HELLO {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let local: [SocketAddr; 2] = [
            ([127, 0, 0, 1], port).into(),
            ([0, 0, 0, 0, 0, 0, 0, 1], port).into(),
        ];
        io::Result::Ok(TcpStream::connect(&local[..]).await)
    })
    .await;
    match reached {
        Ok(Ok(Ok(server))) => {
            let _ = server.set_nodelay(true);
            if AsyncWriteExt::write_all(&mut send, &[CONNECTED])
                .await
                .is_ok()
            {
                splice(server, send, receive).await;
            }
        }
        Ok(Ok(Err(_))) => {
            let _ = AsyncWriteExt::write_all(&mut send, &[NO_SSH_SERVER]).await;
        }
        // Not the protocol, or nothing said: the stream ends unanswered.
        Ok(Err(_)) | Err(_) => {}
    }
}

/// Copies both ways until both have ended, or either failed.
async fn splice(
    mut near: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    send: SendStream,
    receive: RecvStream,
) {
    let mut far = tokio::io::join(receive, send);
    let _ = tokio::io::copy_bidirectional_with_sizes(&mut near, &mut far, BUFFER, BUFFER).await;
}

/// What a splice holds each way: enough that file transfers and terminal
/// output do not wake it for every packet.
const BUFFER: usize = 64 * 1024;
