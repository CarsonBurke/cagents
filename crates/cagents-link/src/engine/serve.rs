//! The computer being reached: lets the computers it lists speak to its own
//! SSH server, and nobody else to anything.
use super::*;
use crate::{
    access::{Access, ENDPOINT_KEY},
    pairing::{
        FromDialler, FromHost, FromServe, INVITATION_LASTS, Invitation, Nonce, PairingFailure,
        Relay, Status, ToServe, code,
    },
};
use iroh::{
    Watcher,
    endpoint::{Incoming, RecvStream, SendStream},
};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWrite, BufReader},
    net::{UnixListener, UnixStream},
    sync::{Semaphore, oneshot},
    time::Instant,
};

/// Handshakes under way at once. Each costs memory and a signature before
/// this computer knows who is asking.
const HANDSHAKES: usize = 32;
/// Once this many are, an address has to show it receives what is sent to it.
const SUSPICIOUS: usize = 8;
/// How long a handshake, or a pairing computer's first message, may take.
const PROMPT: Duration = Duration::from_secs(10);
/// How often to look whether every connected computer is still listed. Only a
/// computer removed without this process being told waits this long.
const RECHECK: Duration = Duration::from_secs(3);

#[derive(Clone, Debug)]
pub struct Options {
    /// The directory of [`Access`].
    pub access: PathBuf,
    /// Where `cagents` asks this process things.
    pub socket: PathBuf,
    pub settings: PathBuf,
}

struct Host {
    options: Options,
    endpoint: Endpoint,
    relays: Vec<String>,
    addresses: Vec<SocketAddr>,
    connected: Mutex<HashMap<usize, Connection>>,
    invitation: Mutex<Option<Open>>,
    handshakes: Arc<Semaphore>,
    /// When a refusal was last logged.
    refused: Mutex<Option<Instant>>,
}

/// The invitation that is open.
struct Open {
    secret: Nonce,
    presented: oneshot::Sender<Presented>,
}

/// A computer that knew the secret.
struct Presented {
    connection: Connection,
    send: SendStream,
    receive: BufReader<RecvStream>,
    name: String,
    ssh_key: String,
    commitment: String,
}

/// Every value locked here is whole between statements, so a thread that
/// panicked holding one left nothing half changed.
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Serves until `stop` resolves.
pub async fn run(options: Options, stop: impl Future<Output = ()>) -> io::Result<()> {
    let access = Access::read(&options.access)?;
    let endpoint = bind(
        read_key(&options.access.join(ENDPOINT_KEY))?,
        relays(&access.relays)?,
        &[
            ([0; 4], access.udp_port).into(),
            ([0; 16], access.udp_port).into(),
        ],
        vec![SSH.to_vec()],
    )
    .await?;
    // Nothing else has made the runtime directory yet when this starts as the
    // computer does.
    if let Some(directory) = options.socket.parent() {
        cagents_os::secure_file::prepare_private_directory(directory)?;
    }
    // The port is this process's now, so no other is serving at this socket.
    match std::fs::remove_file(&options.socket) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let control = UnixListener::bind(&options.socket)?;
    let host = Arc::new(Host {
        options,
        endpoint,
        relays: access.relays,
        addresses: access.addresses,
        connected: Mutex::default(),
        invitation: Mutex::default(),
        handshakes: Arc::new(Semaphore::new(HANDSHAKES)),
        refused: Mutex::default(),
    });

    let mut sleep = Sleep::new();
    let mut checked = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tokio::pin!(stop);
    loop {
        tokio::select! {
            incoming = host.endpoint.accept() => match incoming {
                Some(incoming) => host.clone().meet(incoming),
                None => break,
            },
            Ok((client, _)) = control.accept() => {
                let host = host.clone();
                tokio::spawn(async move {
                    // The client left, or is not one: there is no one to tell.
                    let _ = host.answer(client).await;
                });
            }
            _ = tick.tick() => {
                match sleep.look() {
                    Woke::No => {}
                    Woke::Briefly => host.endpoint.network_change().await,
                    Woke::Forgotten => {
                        for connection in locked(&host.connected).values() {
                            connection.close(0_u32.into(), b"slept");
                        }
                        host.endpoint.network_change().await;
                    }
                }
                if checked.elapsed() >= RECHECK {
                    checked = Instant::now();
                    host.sweep();
                }
            }
            () = &mut stop => break,
        }
    }
    let _ = std::fs::remove_file(&host.options.socket);
    let _ = tokio::time::timeout(Duration::from_secs(1), host.endpoint.close()).await;
    Ok(())
}

impl Host {
    /// The port of the SSH server `peer` may speak to now, if any. Read afresh
    /// every time: what cannot be read lets nobody in.
    fn admitted(&self, peer: PeerId) -> Option<u16> {
        if !switched_on(&self.options.settings) {
            return None;
        }
        let access = Access::read(&self.options.access).ok()?;
        access.admits(peer).then_some(access.ssh_port)
    }

    /// Ends the connections of computers that may no longer be here.
    fn sweep(&self) {
        locked(&self.connected).retain(|_, connection| {
            let admitted = self.admitted(peer_id(connection.remote_id())).is_some();
            if !admitted {
                self.refuse(connection);
            }
            admitted
        });
    }

    fn refuse(&self, connection: &Connection) {
        connection.close(NOT_LISTED.into(), b"not listed");
        // One line now and then: strangers decide how often this happens.
        let mut last = locked(&self.refused);
        if last.is_none_or(|last| last.elapsed() >= PROMPT) {
            *last = Some(Instant::now());
            eprintln!(
                "refused {}, which is not paired with this computer",
                connection.remote_id()
            );
        }
    }

    fn meet(self: Arc<Self>, incoming: Incoming) {
        // Ignored rather than refused when there is no room: a paired
        // computer must not be told that it is not.
        let Ok(permit) = self.handshakes.clone().try_acquire_owned() else {
            incoming.ignore();
            return;
        };
        if self.handshakes.available_permits() < HANDSHAKES - SUSPICIOUS
            && !incoming.remote_addr_validated()
        {
            // An error only says that it was validated after all.
            let _ = incoming.retry();
            return;
        }
        tokio::spawn(async move {
            // The handshake proves which ID the peer has. Nothing else it
            // sends is read before that ID is looked up.
            let Ok(Ok(connection)) = tokio::time::timeout(PROMPT, incoming).await else {
                return;
            };
            if connection.alpn() == PAIR {
                // Anyone may get this far while an invitation is open, so this
                // counts as part of the handshake.
                self.introduce(connection).await;
                drop(permit);
            } else {
                drop(permit);
                self.serve(connection).await;
            }
        });
    }

    async fn serve(&self, connection: Connection) {
        let peer = peer_id(connection.remote_id());
        // Listed as connected before it is looked up, so that a computer
        // removed meanwhile is found by the one or the other.
        locked(&self.connected).insert(connection.stable_id(), connection.clone());
        if self.admitted(peer).is_none() {
            self.refuse(&connection);
        }
        while let Ok((send, receive)) = connection.accept_bi().await {
            let Some(port) = self.admitted(peer) else {
                self.refuse(&connection);
                break;
            };
            tokio::spawn(tunnel::forward(port, send, receive));
        }
        locked(&self.connected).remove(&connection.stable_id());
    }

    /// Hands a computer that knows the open invitation's secret to whoever
    /// opened it. The secret works once, whatever comes of it.
    async fn introduce(&self, connection: Connection) {
        let hello = tokio::time::timeout(PROMPT, async {
            let (send, receive) = connection.accept_bi().await?;
            let mut receive = BufReader::new(receive);
            io::Result::Ok((
                send,
                wire::receive::<FromDialler>(&mut receive).await?,
                receive,
            ))
        })
        .await;
        if let Ok(Ok((
            send,
            FromDialler::Hello {
                secret,
                name,
                ssh_key,
                commitment,
            },
            receive,
        ))) = hello
            && let Some(open) =
                locked(&self.invitation).take_if(|open| open.secret.matches(&secret))
        {
            let presented = Presented {
                connection: connection.clone(),
                send,
                receive,
                name,
                ssh_key,
                commitment,
            };
            if open.presented.send(presented).is_ok() {
                return;
            }
        }
        connection.close(NO_INVITATION.into(), b"no such invitation");
    }

    fn status(&self) -> Status {
        let address = self.endpoint.addr();
        let mut addresses = self.addresses.clone();
        for address in address.ip_addrs() {
            if !addresses.contains(address) {
                addresses.push(*address);
            }
        }
        let mut home = self.endpoint.home_relay_status();
        let statuses = home.get();
        Status {
            id: peer_id(self.endpoint.id()),
            addresses,
            relays: self
                .relays
                .iter()
                .map(|url| {
                    let status = statuses.iter().find(|status| {
                        url.parse::<RelayUrl>()
                            .is_ok_and(|url| *status.url() == url)
                    });
                    Relay {
                        url: url.clone(),
                        connected: status.is_some_and(|status| status.is_connected()),
                        error: status
                            .and_then(|status| status.last_error())
                            .map(ToString::to_string),
                    }
                })
                .collect(),
            connected: locked(&self.connected)
                .values()
                .map(|connection| peer_id(connection.remote_id()))
                .collect(),
        }
    }

    /// Answers one `cagents` command. The socket's directory keeps others
    /// out; this makes sure of it.
    async fn answer(self: Arc<Self>, client: UnixStream) -> io::Result<()> {
        if client.peer_cred()?.uid() != cagents_os::user_runtime::current_uid() {
            return Ok(());
        }
        let (read, mut write) = client.into_split();
        let mut read = BufReader::new(read);
        loop {
            match wire::receive(&mut read).await? {
                ToServe::Status => {
                    wire::send(&mut write, &FromServe::Status(self.status())).await?;
                }
                ToServe::Reload => {
                    self.sweep();
                    wire::send(&mut write, &FromServe::Reloaded).await?;
                }
                ToServe::Invite { name } => {
                    let last = match self.invite(name, &mut read, &mut write).await {
                        Ok(()) => FromServe::Paired,
                        Err(reason) => FromServe::Failed { reason },
                    };
                    return wire::send(&mut write, &last).await;
                }
                ToServe::Answer { .. } | ToServe::Grant(_) | ToServe::Listed => return Ok(()),
            }
        }
    }

    async fn invite(
        &self,
        name: String,
        read: &mut (impl AsyncBufReadExt + Unpin),
        write: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), PairingFailure> {
        const LOST: PairingFailure = PairingFailure::Interrupted;
        if !switched_on(&self.options.settings) {
            return Err(PairingFailure::Link(Failure::Off));
        }
        let secret = Nonce::random().map_err(|_| LOST)?;
        let status = self.status();
        let invitation = Invitation {
            endpoint: status.id,
            name,
            secret,
            relays: self.relays.clone(),
            addresses: status.addresses,
        };
        let presented = {
            let (sender, presented) = oneshot::channel();
            // Replacing one that was open closes it.
            *locked(&self.invitation) = Some(Open {
                secret,
                presented: sender,
            });
            let _closing = Closing(self, secret);
            self.endpoint.set_alpns(vec![SSH.to_vec(), PAIR.to_vec()]);
            let text = invitation.encode().map_err(|_| LOST)?;
            wire::send(write, &FromServe::Invitation { text })
                .await
                .map_err(|_| LOST)?;
            tokio::select! {
                presented = presented => presented.map_err(|_| PairingFailure::InvitationClosed)?,
                () = tokio::time::sleep(INVITATION_LASTS) => return Err(PairingFailure::TimedOut),
                // Nothing is due from the command now, so it has gone.
                _ = read.fill_buf() => return Err(LOST),
            }
        };
        let connection = presented.connection.clone();
        let result = tokio::time::timeout(INVITATION_LASTS, self.pair(presented, read, write))
            .await
            .unwrap_or(Err(PairingFailure::TimedOut));
        let (code, reason): (u32, &[u8]) = match result {
            Ok(()) => (0, b"paired"),
            Err(PairingFailure::TimedOut) => (TOO_LONG, b"too long"),
            Err(_) => (DECLINED, b"declined"),
        };
        connection.close(code.into(), reason);
        result
    }

    async fn pair(
        &self,
        presented: Presented,
        read: &mut (impl AsyncBufReadExt + Unpin),
        write: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), PairingFailure> {
        const LOST: PairingFailure = PairingFailure::Interrupted;
        let Presented {
            connection,
            mut send,
            mut receive,
            name,
            ssh_key,
            commitment,
        } = presented;
        let lost = |_| pair::ended(connection.close_reason());
        let ours = Nonce::random().map_err(|_| LOST)?;
        wire::send(&mut send, &FromHost::Welcome { nonce: ours })
            .await
            .map_err(lost)?;
        let theirs = match wire::receive(&mut receive).await.map_err(lost)? {
            FromDialler::Reveal { nonce } if nonce.commitment() == commitment => nonce,
            _ => return Err(LOST),
        };
        let id = peer_id(connection.remote_id());
        let code = code(peer_id(self.endpoint.id()), id, &ssh_key, ours, theirs);
        let request = FromServe::Request {
            id,
            name,
            ssh_key,
            code,
        };
        wire::send(write, &request).await.map_err(|_| LOST)?;

        // Either person may be first, and either saying no ends it at once.
        let here = async {
            match wire::receive(read).await {
                Ok(ToServe::Answer { accept: true }) => Ok(()),
                _ => Err(PairingFailure::Declined),
            }
        };
        let there = async {
            match wire::receive(&mut receive).await.map_err(lost)? {
                FromDialler::Confirm => Ok(()),
                _ => Err(LOST),
            }
        };
        tokio::try_join!(here, there)?;

        wire::send(write, &FromServe::Confirmed)
            .await
            .map_err(|_| LOST)?;
        let Ok(ToServe::Grant(grant)) = wire::receive(read).await else {
            return Err(LOST);
        };
        wire::send(&mut send, &FromHost::Accepted(grant))
            .await
            .map_err(lost)?;
        let FromDialler::Saved = wire::receive(&mut receive).await.map_err(lost)? else {
            return Err(LOST);
        };
        wire::send(write, &FromServe::Saved)
            .await
            .map_err(|_| LOST)?;
        let Ok(ToServe::Listed) = wire::receive(read).await else {
            return Err(LOST);
        };
        match connection.close_reason() {
            None => Ok(()),
            gone => Err(pair::ended(gone)),
        }
    }
}

/// Closes an invitation, however waiting for it ended.
struct Closing<'a>(&'a Host, Nonce);

impl Drop for Closing<'_> {
    fn drop(&mut self) {
        let mut open = locked(&self.0.invitation);
        open.take_if(|open| open.secret.matches(&self.1));
        // One opened since keeps its protocol.
        if open.is_none() {
            self.0.endpoint.set_alpns(vec![SSH.to_vec()]);
        }
    }
}
