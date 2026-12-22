//! This daemon's side of device links; see [`crate::device_trust`].
//!
//! The links this computer made, and the computers linked to this one, live
//! in `device-trust.json` beside the workspace registry, readable only by the
//! user. A peer's challenges and the capabilities its sessions hold exist only
//! in memory. A capability ends with its connection, when it lapses unproved
//! after [`CAPABILITY_LIFETIME`], or when its peer is forgotten or re-keyed;
//! the daemon then closes that connection.

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::Instant,
};

use serde::{Deserialize, Serialize};

use crate::{
    agent_execution::{Authority, Lineage, Origin, permission::Ceiling},
    device_trust::{CAPABILITY_LIFETIME, Claim, LinkKey, LinkStatus, Reply, Request, SECRET_BYTES},
    host::{
        delivery::DeliveryQueue,
        state::{ClientId, HostLock, SharedHost},
    },
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
};

/// Each peer capability begins with this, so it can never be mistaken for a
/// session's own, which is a bare UUID.
const CAPABILITY_PREFIX: &str = "peer-";
const MAX_LINKS: usize = 64;
const MAX_PEERS: usize = 64;
const MAX_LABEL_CHARS: usize = 64;
const MAX_STORE_BYTES: u64 = 256 * 1024;

/// Linked computers' challenges and capabilities, by connection.
#[derive(Default)]
pub(crate) struct Peers {
    challenges: BTreeMap<ClientId, [u8; SECRET_BYTES]>,
    /// Each connection a linked computer proved, with the capability its
    /// latest proof issued. An entry stays after its capability ends, so the
    /// connection is refused everything, never treated as a person's, until
    /// it closes.
    connections: BTreeMap<ClientId, Capability>,
    /// Each connection a linked computer's daemon proved to carry its
    /// sessions' mail. Like a session's, an entry stays after it ends, so
    /// the connection is refused everything until it closes.
    relays: BTreeMap<ClientId, RelayCapability>,
    /// The thread that closes connections whose capability lapsed, while any
    /// capability is live.
    reaper: Option<std::thread::Thread>,
}

/// Leaf-locked handle to the host's [`Peers`], shared between `HostLock` and
/// `HostState` so capability verification, relay checks, challenges, and
/// steady-state lease reaping do not serialize on `HostMutex<HostState>`.
///
/// Lock order: if both `HostMutex<HostState>` and this lock are held (such as
/// during peer revocation, authentication, or client disconnect),
/// `HostMutex<HostState>` is always acquired first.
#[derive(Clone, Default)]
pub(crate) struct SharedPeers(Arc<Mutex<Peers>>);

impl SharedPeers {
    pub(in crate::host) fn lock(&self) -> std::sync::MutexGuard<'_, Peers> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn disconnect(&self, client: ClientId) {
        self.lock().disconnect(client);
    }

    pub(in crate::host) fn ended(&self, client: ClientId) -> bool {
        self.lock().ended(client)
    }

    pub(in crate::host) fn relays(&self, client: ClientId) -> bool {
        self.lock().relays(client)
    }

    pub(in crate::host) fn issued_to(&self, token: &str, client: ClientId) -> bool {
        self.lock().issued_to(token, client)
    }

    pub(in crate::host) fn relayed_peers(&self) -> std::collections::BTreeSet<uuid::Uuid> {
        self.lock().relayed_peers()
    }

    pub(crate) fn lineage(&self, token: &str) -> Option<Lineage> {
        self.lock().lineage(token)
    }

    #[cfg(test)]
    pub(in crate::host) fn issue(
        &self,
        client: ClientId,
        peer: uuid::Uuid,
        lineage: Lineage,
        ceiling: Ceiling,
    ) -> String {
        self.lock().issue(client, peer, lineage, ceiling)
    }

    #[cfg(test)]
    pub(in crate::host) fn lapse_now(&self, client: ClientId) {
        self.lock().lapse_now(client);
    }
}

struct Capability {
    token: String,
    peer: uuid::Uuid,
    lineage: Lineage,
    /// The ceiling the linked computer's daemon vouched for: the session's
    /// own there, which the agents it starts here never exceed.
    ceiling: Ceiling,
    /// When it lapses unless the connection proves itself again.
    expires: Instant,
    /// Ended, because it lapsed or its peer was forgotten or re-keyed. Its
    /// connection is being closed.
    revoked: bool,
}

impl Capability {
    fn live(&self, now: Instant) -> bool {
        !self.revoked && now < self.expires
    }
}

/// What a connection that relays a linked computer's mail may do: relay for
/// that peer, and nothing else, until it closes or the peer is forgotten or
/// re-keyed. Unlike a session's, it vouches for no one's ceiling, so nothing
/// it holds can grow stale while it stays open.
struct RelayCapability {
    peer: uuid::Uuid,
    revoked: bool,
}

impl Peers {
    fn challenge(&mut self, client: ClientId) -> io::Result<[u8; SECRET_BYTES]> {
        let mut nonce = [0; SECRET_BYTES];
        crate::fs_safety::fill_random(&mut nonce)?;
        self.challenges.insert(client, nonce);
        Ok(nonce)
    }

    /// The challenge `client` was sent, which a proof may answer only once.
    fn take_challenge(&mut self, client: ClientId) -> Option<[u8; SECRET_BYTES]> {
        self.challenges.remove(&client)
    }

    pub(in crate::host) fn issue(
        &mut self,
        client: ClientId,
        peer: uuid::Uuid,
        lineage: Lineage,
        ceiling: Ceiling,
    ) -> String {
        // A connection holds one capability: proving it again replaces the
        // last, with whatever ceiling the new proof vouched for.
        let token = format!("{CAPABILITY_PREFIX}{}", uuid::Uuid::new_v4().simple());
        self.connections.insert(
            client,
            Capability {
                token: token.clone(),
                peer,
                lineage,
                ceiling,
                expires: Instant::now() + CAPABILITY_LIFETIME,
                revoked: false,
            },
        );
        token
    }

    /// The live capability `token` names.
    fn live(&self, token: &str) -> Option<&Capability> {
        let now = Instant::now();
        self.connections
            .values()
            .find(|capability| capability.token == token && capability.live(now))
    }

    /// The peer lineage a capability acts for, while it is live.
    pub(crate) fn lineage(&self, token: &str) -> Option<Lineage> {
        self.live(token).map(|capability| capability.lineage)
    }

    /// Whether `token` is the live capability `client`'s proof was issued.
    pub(in crate::host) fn issued_to(&self, token: &str, client: ClientId) -> bool {
        self.connections
            .get(&client)
            .is_some_and(|capability| capability.token == token && capability.live(Instant::now()))
    }

    /// Whether `client` was proved for a linked computer's session, or its
    /// relay, whose capability has since ended. Such a connection may do
    /// nothing more.
    pub(in crate::host) fn ended(&self, client: ClientId) -> bool {
        let now = Instant::now();
        self.connections
            .get(&client)
            .is_some_and(|capability| !capability.live(now))
            || self.relays.get(&client).is_some_and(|relay| relay.revoked)
    }

    /// Whether `client` relays a linked computer's mail, which is all it may
    /// do.
    pub(in crate::host) fn relays(&self, client: ClientId) -> bool {
        self.relays.contains_key(&client)
    }

    /// The peers a connection relays mail for now.
    pub(in crate::host) fn relayed_peers(&self) -> std::collections::BTreeSet<uuid::Uuid> {
        self.relays
            .values()
            .filter(|relay| !relay.revoked)
            .map(|relay| relay.peer)
            .collect()
    }

    /// The peer `client` relays for, while its capability is live.
    pub(in crate::host) fn relay_peer(&self, client: ClientId) -> Option<uuid::Uuid> {
        self.relays
            .get(&client)
            .filter(|relay| !relay.revoked)
            .map(|relay| relay.peer)
    }

    fn issue_relay(&mut self, client: ClientId, peer: uuid::Uuid) {
        self.relays.insert(
            client,
            RelayCapability {
                peer,
                revoked: false,
            },
        );
    }

    /// Ends every capability `peer`'s connections hold, returning those
    /// connections to close.
    fn revoke(&mut self, peer: uuid::Uuid) -> Vec<ClientId> {
        let sessions = self
            .connections
            .iter_mut()
            .filter(|(_, capability)| capability.peer == peer && !capability.revoked)
            .map(|(client, capability)| {
                capability.revoked = true;
                *client
            });
        let relays = self
            .relays
            .iter_mut()
            .filter(|(_, relay)| relay.peer == peer && !relay.revoked)
            .map(|(client, relay)| {
                relay.revoked = true;
                *client
            });
        sessions.chain(relays).collect()
    }

    /// Ends the capabilities that lapsed by `now`, returning their
    /// connections to close and when the next live one lapses.
    fn lapse(&mut self, now: Instant) -> (Vec<ClientId>, Option<Instant>) {
        let mut lapsed = Vec::new();
        let mut next = None::<Instant>;
        for (client, capability) in &mut self.connections {
            if capability.revoked {
                continue;
            }
            if now < capability.expires {
                next = Some(next.map_or(capability.expires, |at| at.min(capability.expires)));
            } else {
                capability.revoked = true;
                lapsed.push(*client);
            }
        }
        (lapsed, next)
    }

    pub(crate) fn disconnect(&mut self, client: ClientId) {
        self.challenges.remove(&client);
        self.connections.remove(&client);
        self.relays.remove(&client);
    }
}

#[cfg(test)]
impl Peers {
    /// Lapses `client`'s capability now and wakes the watcher, as if its
    /// lifetime had passed unproved.
    pub(in crate::host) fn lapse_now(&mut self, client: ClientId) {
        if let Some(capability) = self.connections.get_mut(&client) {
            capability.expires = Instant::now();
        }
        if let Some(reaper) = &self.reaper {
            reaper.unpark();
        }
    }
}

/// Closes those connections, discarding what was queued for them. Called
/// without the host lock, since a backlog can hold whole terminal frames. A
/// closed connection's state is cleared as it leaves; until then it is
/// refused everything.
fn close(queues: Vec<Arc<DeliveryQueue>>) {
    for delivery in queues {
        delivery.abort("its device capability ended");
    }
}

/// Starts the thread that closes connections as their capabilities lapse,
/// unless it is running. It runs only while a capability is live.
fn watch_lapses(host: &SharedHost, peers: &mut Peers) {
    if peers.reaper.is_some() {
        return;
    }
    let weak = Arc::downgrade(host);
    match std::thread::Builder::new()
        .name("cagentsd-device-capabilities".into())
        .spawn(move || reap(&weak))
    {
        Ok(handle) => peers.reaper = Some(handle.thread().clone()),
        // Every use still checks a capability's lifetime; only the prompt
        // close of an idle connection is lost.
        Err(error) => tracing::warn!(%error, "cannot watch device capabilities lapse"),
    }
}

fn reap(host: &Weak<HostLock>) {
    loop {
        let Some(shared) = host.upgrade() else {
            return;
        };
        let (lapsed, next) = {
            let mut peers = shared.peers().lock();
            let (lapsed, next) = peers.lapse(Instant::now());
            if next.is_none() {
                // Decided under the peers lock, so a capability issued after
                // this starts a new watcher.
                peers.reaper = None;
            }
            (lapsed, next)
        };
        if !lapsed.is_empty() {
            let delivery = shared.watchers().deliveries_for(&lapsed);
            close(delivery);
        }
        drop(shared);
        let Some(next) = next else {
            return;
        };
        std::thread::park_timeout(next.saturating_duration_since(Instant::now()));
    }
}

/// Whether `authority` is a peer capability, which only this daemon's
/// connections can hold.
pub(crate) fn is_peer_capability(authority: &Authority) -> bool {
    authority
        .token()
        .is_some_and(|token| token.starts_with(CAPABILITY_PREFIX))
}

/// The ceiling a peer capability's session has, or `None` when `authority`
/// is not one. A capability whose connection has ended is refused.
pub(crate) fn peer_ceiling(
    host: &SharedHost,
    authority: &Authority,
) -> Option<Result<Ceiling, String>> {
    let token = authority.token()?;
    if !token.starts_with(CAPABILITY_PREFIX) {
        return None;
    }
    let peers = host.peers().lock();
    Some(
        peers
            .live(token)
            .map(|capability| capability.ceiling.clone())
            .ok_or_else(ended),
    )
}

pub(in crate::host) fn ended() -> String {
    "This device capability has ended; run the command again".to_owned()
}

/// The origin a peer capability acts as, or `None` when `authority` is not
/// one. A capability whose connection has ended is refused rather than
/// treated as some other kind of caller.
pub(crate) fn peer_origin(
    host: &SharedHost,
    authority: &Authority,
) -> Option<Result<Origin, String>> {
    let token = authority.token()?;
    if !token.starts_with(CAPABILITY_PREFIX) {
        return None;
    }
    Some(
        host.peers()
            .lineage(token)
            .map(|parent| Origin::Child { parent })
            .ok_or_else(ended),
    )
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    links: Vec<StoredLink>,
    #[serde(default)]
    peers: Vec<StoredPeer>,
}

/// A device this computer linked to.
#[derive(Serialize, Deserialize)]
struct StoredLink {
    device: String,
    /// The peer this computer is on that device.
    peer: uuid::Uuid,
    key: StoredKey,
    agents_allowed: bool,
    /// Whether the automations here may answer the prompts waiting there.
    #[serde(default)]
    prompts_allowed: bool,
    linked_at: u64,
}

/// A computer linked to this one.
#[derive(Serialize, Deserialize)]
struct StoredPeer {
    peer: uuid::Uuid,
    label: String,
    key: StoredKey,
    linked_at: u64,
}

/// A key written as hexadecimal.
#[derive(Clone)]
struct StoredKey(LinkKey);

impl Serialize for StoredKey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&crate::digest::hex(self.0.bytes()))
    }
}

impl<'de> Deserialize<'de> for StoredKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let hex = String::deserialize(deserializer)?;
        let invalid = || serde::de::Error::custom("a link key is 64 hexadecimal digits");
        if hex.len() != SECRET_BYTES * 2 || !hex.is_ascii() {
            return Err(invalid());
        }
        let mut bytes = [0; SECRET_BYTES];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte =
                u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).map_err(|_| invalid())?;
        }
        Ok(Self(LinkKey::from_bytes(bytes)))
    }
}

/// Serializes this daemon's reads and writes of its store.
static STORE: Mutex<()> = Mutex::new(());

fn store_path() -> Result<PathBuf, String> {
    crate::instance::project_dirs()
        .map(|dirs| dirs.data_dir().join("device-trust.json"))
        .ok_or_else(|| "the data directory is unavailable".to_owned())
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

impl Store {
    fn load(path: &Path) -> Result<Self, String> {
        use std::io::Read;
        let file = match crate::secure_file::open_existing_private_file_readonly(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(format!("could not read {}: {error}", path.display())),
        };
        let mut bytes = Vec::new();
        file.take(MAX_STORE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?;
        if bytes.len() as u64 > MAX_STORE_BYTES {
            return Err(format!("{} is larger than it can be", path.display()));
        }
        serde_json::from_slice(&bytes)
            .map_err(|error| format!("{} is not readable: {error}", path.display()))
    }

    fn save(&self, path: &Path) -> Result<(), String> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let directory = path
            .parent()
            .ok_or_else(|| "the device trust store has no directory".to_owned())?;
        let failed = |error: io::Error| format!("could not save {}: {error}", path.display());
        crate::secure_file::prepare_private_directory(directory).map_err(failed)?;
        let mut bytes = serde_json::to_vec_pretty(self).map_err(|error| error.to_string())?;
        bytes.push(b'\n');
        let temporary = directory.join(format!(
            ".device-trust-{}.json",
            uuid::Uuid::new_v4().simple()
        ));
        let result = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(&temporary, path)?;
            std::fs::File::open(directory)?.sync_all()
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result.map_err(failed)
    }

    fn link(&self, device: &str) -> Option<&StoredLink> {
        self.links.iter().find(|link| link.device == device)
    }

    fn peer(&self, peer: uuid::Uuid) -> Option<&StoredPeer> {
        self.peers.iter().find(|stored| stored.peer == peer)
    }

    fn apply(&mut self, request: Request) -> Result<(Reply, bool), String> {
        Ok(match request {
            Request::Links => (
                Reply::Links(
                    self.links
                        .iter()
                        .map(|link| LinkStatus {
                            device: link.device.clone(),
                            peer: link.peer,
                            agents_allowed: link.agents_allowed,
                            linked_at: link.linked_at,
                        })
                        .collect(),
                ),
                false,
            ),
            Request::SaveLink {
                device,
                peer,
                key,
                agents_allowed,
            } => {
                crate::device::validate_name(&device).map_err(|error| error.to_string())?;
                let replaced = self
                    .links
                    .iter()
                    .position(|link| link.device == device)
                    .map(|index| self.links.remove(index).peer);
                if self.links.len() >= MAX_LINKS {
                    return Err(format!(
                        "cagents keeps at most {MAX_LINKS} device links; unlink one first"
                    ));
                }
                self.links.push(StoredLink {
                    device,
                    peer,
                    key: StoredKey(key),
                    agents_allowed,
                    prompts_allowed: false,
                    linked_at: now(),
                });
                self.links.sort_by(|a, b| a.device.cmp(&b.device));
                (Reply::Saved { replaced }, true)
            }
            Request::SetAgentsAllowed { device, allowed } => {
                let link = self
                    .links
                    .iter_mut()
                    .find(|link| link.device == device)
                    .ok_or_else(|| crate::device_trust::unlinked(&device))?;
                let changed = link.agents_allowed != allowed;
                link.agents_allowed = allowed;
                (Reply::Updated, changed)
            }
            Request::RemoveLink { device } => {
                let peer = self
                    .links
                    .iter()
                    .position(|link| link.device == device)
                    .map(|index| self.links.remove(index).peer);
                (Reply::Removed { peer }, peer.is_some())
            }
            Request::RegisterPeer { peer, label, key } => {
                let label: String = label
                    .chars()
                    .filter(|character| !character.is_control())
                    .take(MAX_LABEL_CHARS)
                    .collect();
                self.peers.retain(|stored| stored.peer != peer);
                if self.peers.len() >= MAX_PEERS {
                    return Err(format!(
                        "This device keeps at most {MAX_PEERS} linked computers; unlink one first"
                    ));
                }
                self.peers.push(StoredPeer {
                    peer,
                    label,
                    key: StoredKey(key),
                    linked_at: now(),
                });
                (Reply::Registered, true)
            }
            Request::ForgetPeer { peer } => {
                let before = self.peers.len();
                self.peers.retain(|stored| stored.peer != peer);
                let existed = self.peers.len() != before;
                (Reply::Forgotten { existed }, existed)
            }
        })
    }
}

fn unavailable(message: String) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
}

/// This daemon's links could not be read or saved: a fault here, not a
/// refusal of the request or a connection failure.
fn store_failed(message: String) -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::Internal,
        format!("its device links are unusable: {message}"),
        false,
    )
}

fn denied(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::PermissionDenied, message, false)
}

/// Answers a person's request about links and peers. The caller has already
/// refused connections that act for an agent session.
pub(crate) fn process(host: &SharedHost, request: Request) -> Result<Reply, ProtocolError> {
    process_with(host, &store_path().map_err(store_failed)?, request)
}

pub(in crate::host) fn process_with(
    host: &SharedHost,
    path: &Path,
    request: Request,
) -> Result<Reply, ProtocolError> {
    // A forgotten or re-keyed peer's open connections were proved with a key
    // it no longer holds, so they end. Under the store lock, so no proof
    // checked against the old key issues a capability after this.
    let ended = match &request {
        Request::RegisterPeer { peer, .. } | Request::ForgetPeer { peer } => Some(*peer),
        _ => None,
    };
    let forgotten = match &request {
        Request::ForgetPeer { peer } => Some(*peer),
        _ => None,
    };
    let relinked = matches!(
        &request,
        Request::SaveLink { .. } | Request::SetAgentsAllowed { .. } | Request::RemoveLink { .. }
    );
    let (reply, revoked) = {
        let _store = STORE.lock().unwrap_or_else(|p| p.into_inner());
        let reply = apply_at(path, request)?;
        let revoked = ended.map(|peer| {
            let clients = host.peers().lock().revoke(peer);
            host.watchers().deliveries_for(&clients)
        });
        (reply, revoked)
    };
    close(revoked.unwrap_or_default());
    // A forgotten computer's sessions' mail stays here, where they can still
    // read it if it is linked again; it is no longer carried there.
    if let Some(peer) = forgotten
        && let Ok(registry) = super::agent_execution::registry(host)
        && let Err(error) = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .forget_peer_lineages(peer)
    {
        tracing::warn!(%error, "cannot forget a computer's sessions' lineages");
    }
    // A relay of an ended peer stops watching for mail and prompts; and this computer's own
    // relays follow its links once they change.
    if ended.is_some() {
        host.mail_posted().notify();
        host.services().prompt_offers().changed();
    }
    if relinked {
        super::agent_execution::mailbox::links_changed(host);
        super::automations::prompts::links_changed(host);
    }
    Ok(reply)
}

#[cfg(test)]
pub(in crate::host) fn process_at(path: &Path, request: Request) -> Result<Reply, ProtocolError> {
    let _store = STORE.lock().unwrap_or_else(|p| p.into_inner());
    apply_at(path, request)
}

/// Applies `request` to the store at `path`; the caller holds [`STORE`].
fn apply_at(path: &Path, request: Request) -> Result<Reply, ProtocolError> {
    let mut store = Store::load(path).map_err(store_failed)?;
    let (reply, changed) = store.apply(request).map_err(unavailable)?;
    if changed {
        store.save(path).map_err(store_failed)?;
    }
    Ok(reply)
}

/// A fresh nonce for `client` to have signed.
pub(crate) fn challenge(
    host: &SharedHost,
    client: ClientId,
) -> Result<[u8; SECRET_BYTES], ProtocolError> {
    host.peers().lock().challenge(client).map_err(|error| {
        ProtocolError::new(
            ProtocolErrorCode::Internal,
            format!("could not make a challenge: {error}"),
            false,
        )
    })
}

/// Checks a linked computer's proof for the challenge `client` was sent and
/// issues the capability its session uses on this connection.
pub(crate) fn authenticate(
    host: &SharedHost,
    client: ClientId,
    peer: uuid::Uuid,
    claim: &Claim,
    proof: &[u8; SECRET_BYTES],
) -> Result<Authority, ProtocolError> {
    authenticate_at(
        &store_path().map_err(store_failed)?,
        host,
        client,
        peer,
        claim,
        proof,
    )
}

pub(in crate::host) fn authenticate_at(
    path: &Path,
    host: &SharedHost,
    client: ClientId,
    peer: uuid::Uuid,
    claim: &Claim,
    proof: &[u8; SECRET_BYTES],
) -> Result<Authority, ProtocolError> {
    let nonce = host
        .peers()
        .lock()
        .take_challenge(client)
        .ok_or_else(|| denied("Ask for a challenge before presenting a device proof"))?;
    // Held until the capability is issued, so forgetting or re-keying the
    // peer meanwhile ends it rather than missing it.
    let _store = STORE.lock().unwrap_or_else(|p| p.into_inner());
    let key = Store::load(path)
        .map_err(store_failed)?
        .peer(peer)
        .map(|stored| stored.key.0.clone())
        .ok_or_else(|| {
            denied("This computer is not linked to this device; a person can link it again with `cagents device link`")
        })?;
    if !crate::device_trust::verify(&key, &nonce, peer, claim, proof) {
        return Err(denied("The device proof is not valid"));
    }
    let ceiling = Ceiling::from_stated(&claim.ceiling).map_err(denied)?;
    let lineage = crate::device_trust::peer_lineage(peer, claim.lineage);
    // The connection acts for the peer session from here on, whether or not
    // it also authenticates with the capability, so it is admitted only to
    // what a session may do.
    let mut standing = host.client_standing().lock();
    let mut peers = host.peers().lock();
    // A connection whose capability ended while this proof was on its way is
    // closing; a proof must not revive it.
    if peers.ended(client) {
        return Err(denied(ended()));
    }
    match standing.agent_clients.get(&client) {
        Some(bound) if *bound != lineage => {
            return Err(denied(
                "This connection already acts for another agent session",
            ));
        }
        _ => {
            standing.agent_clients.insert(client, lineage);
        }
    }
    let token = peers.issue(client, peer, lineage, ceiling);
    watch_lapses(host, &mut peers);
    drop(peers);
    let authority = Authority::session(token);
    // What the connection types into a terminal is held to the session's
    // ceiling, as on a local session's own connection.
    standing
        .agent_client_authorities
        .insert(client, authority.clone());
    drop(standing);
    // Mail left here for the session goes to its computer.
    if let Ok(registry) = super::agent_execution::registry(host)
        && let Err(error) = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .note_peer_lineage(peer, claim.lineage, lineage, super::agent_execution::now())
    {
        tracing::warn!(%error, "cannot record a linked computer's session; its mail here stays here");
    }
    Ok(authority)
}

/// Where this daemon keeps its links and peers.
pub(in crate::host) fn trust_path() -> Result<PathBuf, ProtocolError> {
    store_path().map_err(store_failed)
}

/// Checks a linked computer's daemon's relay proof for the challenge
/// `client` was sent. From then on the connection may only relay that
/// peer's mail, until it closes or the peer is forgotten or re-keyed.
pub(in crate::host) fn authenticate_relay_at(
    path: &Path,
    host: &SharedHost,
    client: ClientId,
    peer: uuid::Uuid,
    proof: &[u8; SECRET_BYTES],
) -> Result<(), ProtocolError> {
    let nonce = {
        let standing = host.client_standing().lock();
        let mut peers = host.peers().lock();
        // Only a daemon relays, over a connection of the person's own: never
        // one that acts for a session, here or on a linked computer.
        if standing.agent_clients.contains_key(&client)
            || peers.connections.contains_key(&client)
            || standing.requires_session_authority(client)
        {
            return Err(denied(
                "Only a linked computer's daemon relays mail, on a connection of its own",
            ));
        }
        peers
            .take_challenge(client)
            .ok_or_else(|| denied("Ask for a challenge before presenting a device proof"))?
    };
    // Held until the capability is issued, so forgetting or re-keying the
    // peer meanwhile ends it rather than missing it.
    let _store = STORE.lock().unwrap_or_else(|p| p.into_inner());
    let key = Store::load(path)
        .map_err(store_failed)?
        .peer(peer)
        .map(|stored| stored.key.0.clone())
        .ok_or_else(|| {
            denied("This computer is not linked to this device; a person can link it again with `cagents device link`")
        })?;
    if !crate::device_trust::verify_relay(&key, &nonce, peer, proof) {
        return Err(denied("The device proof is not valid"));
    }
    let mut peers = host.peers().lock();
    if peers.ended(client) {
        return Err(denied(ended()));
    }
    if peers
        .relays
        .get(&client)
        .is_some_and(|relay| relay.peer != peer)
    {
        return Err(denied(
            "This connection already relays for another computer",
        ));
    }
    peers.issue_relay(client, peer);
    Ok(())
}

/// The label the person's link gave the linked computer `peer`, by which
/// messages from its sessions name it.
pub(in crate::host) fn peer_label_at(path: &Path, peer: uuid::Uuid) -> Option<String> {
    let _store = STORE.lock().unwrap_or_else(|p| p.into_inner());
    Store::load(path)
        .ok()?
        .peer(peer)
        .map(|stored| stored.label.clone())
        .filter(|label| !label.is_empty())
}

/// What a connection this daemon keeps to a linked device is for, each of
/// which a person allows by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::host) enum Purpose {
    /// Carrying the mail of sessions here that use the device.
    Mail,
    /// Answering the device's prompts with the automations here.
    Prompts,
}

impl StoredLink {
    fn allows(&self, purpose: Purpose) -> bool {
        match purpose {
            Purpose::Mail => self.agents_allowed,
            Purpose::Prompts => self.prompts_allowed,
        }
    }
}

/// What this daemon presents to reach `device` for `purpose`: the peer its
/// link names this computer as, and the relay proof for `nonce`, while a
/// person allows it.
pub(in crate::host) fn sign_relay(
    device: &str,
    nonce: &[u8; SECRET_BYTES],
    purpose: Purpose,
) -> Result<(uuid::Uuid, [u8; SECRET_BYTES]), ProtocolError> {
    let path = store_path().map_err(store_failed)?;
    let _store = STORE.lock().unwrap_or_else(|p| p.into_inner());
    let store = Store::load(&path).map_err(store_failed)?;
    let link = store
        .link(device)
        .ok_or_else(|| denied(crate::device_trust::unlinked(device)))?;
    if !link.allows(purpose) {
        return Err(denied(match purpose {
            Purpose::Mail => crate::device_trust::not_allowed(device),
            Purpose::Prompts => crate::device_trust::prompts_not_allowed(device),
        }));
    }
    Ok((
        link.peer,
        crate::device_trust::relay_proof(&link.key.0, nonce, link.peer),
    ))
}

/// The devices a person allows this computer to reach for `purpose`.
pub(in crate::host) fn allowed_devices(purpose: Purpose) -> Result<Vec<String>, String> {
    let path = store_path()?;
    let _store = STORE.lock().unwrap_or_else(|p| p.into_inner());
    Ok(Store::load(&path)?
        .links
        .iter()
        .filter(|link| link.allows(purpose))
        .map(|link| link.device.clone())
        .collect())
}

/// Every linked device, and whether automations here may answer its prompts.
pub(in crate::host) fn prompt_devices() -> Result<Vec<(String, bool)>, String> {
    let path = store_path()?;
    let _store = STORE.lock().unwrap_or_else(|p| p.into_inner());
    Ok(Store::load(&path)?
        .links
        .into_iter()
        .map(|link| (link.device, link.prompts_allowed))
        .collect())
}

/// Lets automations here answer `device`'s prompts, or stops them. Returns
/// whether that changed anything.
pub(in crate::host) fn allow_prompts(device: &str, allowed: bool) -> Result<bool, String> {
    let path = store_path()?;
    let _store = STORE.lock().unwrap_or_else(|p| p.into_inner());
    let mut store = Store::load(&path)?;
    let link = store
        .links
        .iter_mut()
        .find(|link| link.device == device)
        .ok_or_else(|| format!("{device} is not linked to this computer"))?;
    if std::mem::replace(&mut link.prompts_allowed, allowed) == allowed {
        return Ok(false);
    }
    store.save(&path)?;
    Ok(true)
}

/// Signs `nonce` from `device` for the live session `authority` was issued
/// to, when a person allowed sessions on this computer to use the device.
pub(crate) fn sign(
    host: &SharedHost,
    authority: &Authority,
    device: &str,
    nonce: &[u8; SECRET_BYTES],
) -> Result<(uuid::Uuid, Claim, [u8; SECRET_BYTES]), ProtocolError> {
    let signed = sign_at(
        &store_path().map_err(store_failed)?,
        host,
        authority,
        device,
        nonce,
    )?;
    // The device now keeps the mail the session gets there for it; relay
    // it from now on, if the connection to the device was down.
    super::agent_execution::mailbox::device_reached(host, device, signed.1.lineage);
    Ok(signed)
}

pub(in crate::host) fn sign_at(
    path: &Path,
    host: &SharedHost,
    authority: &Authority,
    device: &str,
    nonce: &[u8; SECRET_BYTES],
) -> Result<(uuid::Uuid, Claim, [u8; SECRET_BYTES]), ProtocolError> {
    if authority.token().is_none() {
        return Err(denied(
            "Only an agent session signs a device challenge; a person's own commands use the device directly",
        ));
    }
    if is_peer_capability(authority) {
        return Err(denied(
            "A session from another computer cannot use this computer's devices",
        ));
    }
    let (origin, session) = super::agent_execution::caller(host, authority).map_err(denied)?;
    let (Origin::Child { parent }, Some(_)) = (origin, session) else {
        return Err(denied(
            "Only a live agent session on this computer can use a device",
        ));
    };
    // A session always has a ceiling; one this daemon cannot read counts as
    // asking, as it does here.
    let ceiling = super::agent_execution::caller_ceiling(host, authority)
        .map_err(denied)?
        .unwrap_or_else(Ceiling::unknown);
    let _store = STORE.lock().unwrap_or_else(|p| p.into_inner());
    let store = Store::load(path).map_err(store_failed)?;
    let link = store
        .link(device)
        .ok_or_else(|| denied(crate::device_trust::unlinked(device)))?;
    if !link.agents_allowed {
        return Err(denied(crate::device_trust::not_allowed(device)));
    }
    let claim = Claim {
        lineage: parent,
        ceiling: ceiling.stated(),
    };
    let proof = crate::device_trust::proof(&link.key.0, nonce, link.peer, &claim);
    Ok((link.peer, claim, proof))
}

#[cfg(test)]
mod tests;
