//! This daemon's side of device links; see [`crate::device_trust`].
//!
//! The links this computer made, and the computers linked to this one, live
//! in `device-trust.json` beside the workspace registry, readable only by the
//! user. A peer's challenges and the capabilities its sessions hold exist only
//! in memory. A capability ends with its connection, when it lapses unproved
//! after [`CAPABILITY_LIFETIME`], or when its peer is forgotten or re-keyed;
//! the daemon then closes that connection.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{
    agent_execution::{Authority, Lineage, Origin, permission::Ceiling},
    automations::prompts::remote::{Answerer, Decider, MAX_DECIDERS},
    device_trust::{
        CAPABILITY_LIFETIME, Claim, LinkId, LinkKey, LinkStatus, Reply, Request, SECRET_BYTES,
    },
    host::{
        delivery::DeliveryQueue,
        state::{ClientId, HostLock, SharedHost},
    },
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
};

pub(in crate::host) mod chosen;

/// Each peer capability begins with this, so it can never be mistaken for a
/// session's own, which is a bare UUID.
const CAPABILITY_PREFIX: &str = "peer-";
const MAX_LINKS: usize = 64;
const MAX_PEERS: usize = 64;
const MAX_LABEL_CHARS: usize = 64;
/// How many ended choices of one linked computer are kept.
const MAX_ENDED: usize = 32;
/// How many choices one let go of itself are kept. All of them and those that
/// answer fit among the ended, so that a stop forgets none it ends.
const MAX_LET_GO: usize = MAX_ENDED - MAX_DECIDERS;
/// What a linked computer is called where its link's label can't be read.
const ANOTHER_COMPUTER: &str = "another computer";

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
    /// The lists of the sessions here each linked computer is given, over
    /// whichever connection it asks.
    listings: BTreeMap<uuid::Uuid, Listings>,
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

    /// Whether `client` is a linked computer's connection of either kind.
    pub(in crate::host) fn linked(&self, client: ClientId) -> bool {
        let peers = self.lock();
        peers.connections.contains_key(&client) || peers.relays.contains_key(&client)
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

    fn begin_request(&self, client: ClientId) -> bool {
        self.lock().begin_request(client, Instant::now())
    }

    fn end_request(&self, client: ClientId) -> bool {
        self.lock().end_request(client, Instant::now())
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CapabilityState {
    /// Active while `now < expires`.
    Live,
    /// Passively lapsed because its lifetime passed unproved. No further
    /// request or renewal is admitted; if an accepted request is already in
    /// flight, the connection stays open until that request queues its reply,
    /// then closes after draining.
    Lapsed,
    /// Explicitly ended because the peer was forgotten or re-keyed. The
    /// connection is aborted at once, even while a request is in flight.
    Revoked,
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
    /// Whether the capability is live, passively lapsed, or explicitly
    /// revoked.
    state: CapabilityState,
    /// Accepted requests currently running on this connection. While non-zero,
    /// a passive lapse marks the capability [`CapabilityState::Lapsed`] and
    /// defers closing the connection until the last in-flight request finishes
    /// queuing its reply.
    in_flight: usize,
}

impl Capability {
    fn live(&self, now: Instant) -> bool {
        self.state == CapabilityState::Live && now < self.expires
    }
}

/// Keeps a peer connection open across a passive capability lapse while an
/// already-accepted request finishes and queues its reply. Explicit revocation
/// (`unlink` or re-key) still aborts the connection at once.
#[must_use = "the request stays in flight only while this guard lives"]
pub(in crate::host) struct InFlightRequest {
    peers: SharedPeers,
    client: ClientId,
    delivery: Arc<DeliveryQueue>,
    active: bool,
}

impl InFlightRequest {
    /// Marks the request done after its reply has been queued. Returns `true`
    /// when the connection's capability passively lapsed while this request
    /// ran and the queue has now been asked to close after draining that reply.
    pub(in crate::host) fn finish(mut self) -> bool {
        self.complete()
    }

    fn complete(&mut self) -> bool {
        if !self.active {
            return false;
        }
        self.active = false;
        if self.peers.end_request(self.client) {
            self.delivery.close_after_drain();
            true
        } else {
            false
        }
    }
}

impl Drop for InFlightRequest {
    fn drop(&mut self) {
        let _ = self.complete();
    }
}

/// Tracks an in-flight request on `client` while it holds a live peer session
/// capability. Returns `None` for local connections, mail relays, and
/// connections whose capability has already ended.
pub(in crate::host) fn begin_request(
    host: &SharedHost,
    client: ClientId,
    delivery: &Arc<DeliveryQueue>,
) -> Option<InFlightRequest> {
    let peers = host.peers();
    if !peers.begin_request(client) {
        return None;
    }
    Some(InFlightRequest {
        peers: peers.clone(),
        client,
        delivery: Arc::clone(delivery),
        active: true,
    })
}

/// What a connection that relays a linked computer's mail may do: relay for
/// that peer, be told which sessions run here, and nothing else, until it
/// closes or the peer is forgotten or re-keyed. Unlike a session's, it
/// vouches for no one's ceiling, so nothing it holds can grow stale while it
/// stays open.
struct RelayCapability {
    peer: uuid::Uuid,
    revoked: bool,
}

/// How the lists of the sessions here go to one linked computer.
struct Listings {
    /// When it may be given the next.
    due: Instant,
    /// Whether the last one failed.
    failing: bool,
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
        let in_flight = self
            .connections
            .get(&client)
            .map_or(0, |capability| capability.in_flight);
        self.connections.insert(
            client,
            Capability {
                token: token.clone(),
                peer,
                lineage,
                ceiling,
                expires: Instant::now() + CAPABILITY_LIFETIME,
                state: CapabilityState::Live,
                in_flight,
            },
        );
        token
    }

    fn begin_request(&mut self, client: ClientId, now: Instant) -> bool {
        let Some(capability) = self.connections.get_mut(&client) else {
            return false;
        };
        if !capability.live(now) {
            return false;
        }
        capability.in_flight += 1;
        true
    }

    /// Finishes one in-flight request for `client`. Returns `true` when no
    /// requests remain in flight and the capability passively lapsed, so the
    /// caller should close the connection after draining the queued reply.
    fn end_request(&mut self, client: ClientId, now: Instant) -> bool {
        let Some(capability) = self.connections.get_mut(&client) else {
            return false;
        };
        capability.in_flight = capability.in_flight.saturating_sub(1);
        if capability.in_flight > 0 {
            return false;
        }
        match capability.state {
            CapabilityState::Live if now >= capability.expires => {
                capability.state = CapabilityState::Lapsed;
                true
            }
            CapabilityState::Lapsed => true,
            CapabilityState::Live | CapabilityState::Revoked => false,
        }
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

    /// Takes `peer`'s turn to have the sessions here listed, which it has
    /// once every `pace` however many connections ask, or says when it is.
    pub(in crate::host) fn take_listing_turn(
        &mut self,
        peer: uuid::Uuid,
        now: Instant,
        pace: Duration,
    ) -> Result<(), Instant> {
        let listings = self.listings.entry(peer).or_insert(Listings {
            due: now,
            failing: false,
        });
        if now < listings.due {
            return Err(listings.due);
        }
        listings.due = now + pace;
        Ok(())
    }

    /// Records whether listing the sessions here for `peer` failed, and
    /// returns whether it did after one that had not.
    pub(in crate::host) fn listing_began_failing(
        &mut self,
        peer: uuid::Uuid,
        failed: bool,
    ) -> bool {
        self.listings
            .get_mut(&peer)
            .is_some_and(|listings| !std::mem::replace(&mut listings.failing, failed) && failed)
    }

    /// Ends every capability `peer`'s connections hold, returning those
    /// connections to close at once (including any that passively lapsed while
    /// waiting for an in-flight request to finish).
    fn revoke(&mut self, peer: uuid::Uuid) -> Vec<ClientId> {
        self.listings.remove(&peer);
        let sessions = self
            .connections
            .iter_mut()
            .filter(|(_, capability)| {
                capability.peer == peer && capability.state != CapabilityState::Revoked
            })
            .map(|(client, capability)| {
                capability.state = CapabilityState::Revoked;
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

    /// Ends the capabilities that lapsed by `now`, returning idle connections
    /// to close immediately and when the next live one lapses. Connections
    /// with an accepted request in flight are marked lapsed so no further
    /// request is admitted, and close once that request finishes queuing its
    /// reply.
    fn lapse(&mut self, now: Instant) -> (Vec<ClientId>, Option<Instant>) {
        let mut lapsed = Vec::new();
        let mut next = None::<Instant>;
        for (client, capability) in &mut self.connections {
            if capability.state != CapabilityState::Live {
                continue;
            }
            if now < capability.expires {
                next = Some(next.map_or(capability.expires, |at| at.min(capability.expires)));
            } else {
                capability.state = CapabilityState::Lapsed;
                if capability.in_flight == 0 {
                    lapsed.push(*client);
                }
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
    /// The automations here that answer the prompts of every device a person
    /// links.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    every_device: BTreeSet<uuid::Uuid>,
}

/// A device this computer linked to.
#[derive(Serialize, Deserialize)]
struct StoredLink {
    device: String,
    /// The peer this computer is on that device.
    peer: uuid::Uuid,
    key: StoredKey,
    agents_allowed: bool,
    linked_at: u64,
    /// Whose prompts are answered from here.
    #[serde(default, skip_serializing_if = "chosen::Prompts::is_empty")]
    prompts: chosen::Prompts,
}

impl StoredLink {
    /// Signs `nonce` by the link `expected` alone.
    fn sign(
        &self,
        expected: LinkId,
        nonce: &[u8; SECRET_BYTES],
    ) -> Result<SignedRelay, ProtocolError> {
        let id = self.id();
        if expected != id {
            return Err(denied(format!("{} was linked again", self.device)));
        }
        Ok(SignedRelay {
            link: id,
            peer: self.peer,
            proof: crate::device_trust::relay_proof(&self.key.0, nonce, self.peer),
        })
    }

    fn id(&self) -> LinkId {
        LinkId::of(self.peer, &self.key.0)
    }
}

/// A computer linked to this one.
#[derive(Serialize, Deserialize)]
struct StoredPeer {
    peer: uuid::Uuid,
    label: String,
    key: StoredKey,
    linked_at: u64,
    /// Its automations that a person lets answer the prompts here. Linking it
    /// again starts over with none. So does a cagents from before this, which
    /// leaves it out when it next writes the store.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    prompt_deciders: Vec<Decider>,
    /// The choices a person here, a new link or another choice for the same
    /// automation ended, the latest last. Its computer may still ask for one,
    /// not knowing. One it let go itself isn't among them: it may ask again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    prompt_choices_ended: Vec<uuid::Uuid>,
    /// Those its computer let go itself, the latest last and one at most of each
    /// automation. It may ask for one again, unless a person stops it first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    prompt_choices_let_go: Vec<LetGo>,
}

/// A choice of this device that its computer let go. Its automation answers
/// nothing here, so what that is called isn't kept.
#[derive(Serialize, Deserialize)]
struct LetGo {
    automation: uuid::Uuid,
    choice: uuid::Uuid,
}

impl From<Decider> for LetGo {
    fn from(decider: Decider) -> Self {
        Self {
            automation: decider.automation,
            choice: decider.choice,
        }
    }
}

impl StoredPeer {
    /// The label its link gave it, unless that names nothing.
    fn name(&self) -> &str {
        if self.label.chars().any(char::is_alphanumeric) {
            &self.label
        } else {
            ANOTHER_COMPUTER
        }
    }

    /// Those of `deciders` whose choice already ended here.
    fn ended(&self, deciders: &[Decider]) -> Vec<uuid::Uuid> {
        let ended = deciders
            .iter()
            .filter(|decider| self.prompt_choices_ended.contains(&decider.choice));
        ended.map(|decider| decider.automation).collect()
    }

    /// Lets exactly `deciders` answer the prompts here, as its computer asked,
    /// and keeps which choices others took the place of.
    fn let_answer(&mut self, deciders: Vec<Decider>) {
        let before = std::mem::replace(&mut self.prompt_deciders, deciders);
        let mut let_go = std::mem::take(&mut self.prompt_choices_let_go);
        let_go.extend(before.into_iter().map(LetGo::from));
        let mut ended = Vec::new();
        let_go.retain(|old| {
            let mut now = self.prompt_deciders.iter();
            let now = now.find(|to| to.automation == old.automation);
            if now.is_some_and(|now| now.choice != old.choice) {
                ended.push(old.choice);
            }
            now.is_none()
        });
        let_go.drain(..let_go.len().saturating_sub(MAX_LET_GO));
        self.prompt_choices_let_go = let_go;
        self.end(ended);
    }

    /// Lets none of its automations answer the prompts here, nor again by the
    /// choices they had. That goes for one it let go too: it may have been
    /// chosen again there before this, and only say so later.
    fn stop_answering(&mut self) {
        let mut stopped = std::mem::take(&mut self.prompt_choices_let_go);
        stopped.extend(self.prompt_deciders.drain(..).map(LetGo::from));
        self.end(stopped.into_iter().map(|old| old.choice).collect());
    }

    fn end(&mut self, choices: Vec<uuid::Uuid>) {
        self.prompt_choices_ended.extend(choices);
        // The oldest are of requests long gone.
        let over = self.prompt_choices_ended.len().saturating_sub(MAX_ENDED);
        self.prompt_choices_ended.drain(..over);
    }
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
        Ok(super::private_store::load(path)?.unwrap_or_default())
    }

    fn save(&self, path: &Path) -> Result<(), String> {
        super::private_store::save(path, self)
    }

    fn link(&self, device: &str) -> Option<&StoredLink> {
        self.links.iter().find(|link| link.device == device)
    }

    /// The link to `device`, where a person allows sessions here to use it.
    fn allowed(&self, device: &str) -> Result<&StoredLink, ProtocolError> {
        let link = self
            .link(device)
            .ok_or_else(|| denied(crate::device_trust::unlinked(device)))?;
        if !link.agents_allowed {
            return Err(denied(crate::device_trust::not_allowed(device)));
        }
        Ok(link)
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
                    linked_at: now(),
                    prompts: chosen::Prompts::default(),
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
                // Linking it again ends what was chosen before, for good.
                let mut before = self.peers.iter_mut();
                let ended = before.find(|stored| stored.peer == peer).map(|stored| {
                    stored.stop_answering();
                    std::mem::take(&mut stored.prompt_choices_ended)
                });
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
                    prompt_deciders: Vec::new(),
                    prompt_choices_ended: ended.unwrap_or_default(),
                    prompt_choices_let_go: Vec::new(),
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
    // A relay of an ended peer stops watching; and this computer's own
    // relays follow its links once they change.
    if ended.is_some() {
        host.mail_posted().notify();
        host.services().prompt_offers().changed();
    }
    if relinked {
        super::agent_execution::mailbox::links_changed(host);
        super::automations::prompts::devices_changed(host);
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
            denied("This computer is not linked to this device; link it again with `cagents device link`")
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
            denied("This computer is not linked to this device; link it again with `cagents device link`")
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

/// What messages here call the linked computer `peer`: the label the
/// person's link gave it or, where there is none to read, another computer.
/// Nothing a sender says of itself changes it.
pub(in crate::host) fn computer_at(path: &Path, peer: uuid::Uuid) -> String {
    let _store = STORE.lock().unwrap_or_else(|p| p.into_inner());
    Store::load(path)
        .ok()
        .and_then(|store| store.peer(peer).map(|stored| stored.name().to_owned()))
        .unwrap_or_else(|| ANOTHER_COMPUTER.to_owned())
}

/// The automations of the linked computer `peer` that the record here lets
/// answer prompts; `None` when it isn't linked.
pub(in crate::host) fn prompt_deciders(
    peer: uuid::Uuid,
) -> Result<Option<Vec<Decider>>, ProtocolError> {
    let store = read()?;
    Ok(store
        .peer(peer)
        .map(|stored| stored.prompt_deciders.clone()))
}

/// The automation `automation` of the linked computer `peer`, while the record
/// here lets it answer prompts.
pub(in crate::host) fn prompt_decider(
    peer: uuid::Uuid,
    automation: uuid::Uuid,
) -> Result<Option<Decider>, ProtocolError> {
    let mut deciders = prompt_deciders(peer)?.unwrap_or_default().into_iter();
    Ok(deciders.find(|decider| decider.automation == automation))
}

/// The refusal of what only a linked computer can be given.
pub(in crate::host) fn not_linked() -> ProtocolError {
    denied("This computer is not linked to this device; link it again with `cagents device link`")
}

/// Whether the record here lets any linked computer answer prompts.
pub(in crate::host) fn prompts_decided_elsewhere() -> Result<bool, ProtocolError> {
    let store = read()?;
    Ok(store
        .peers
        .iter()
        .any(|stored| !stored.prompt_deciders.is_empty()))
}

/// Those of `deciders` whose choice already ended here, so that only another
/// lets them answer again.
pub(in crate::host) fn ended_deciders(
    peer: uuid::Uuid,
    deciders: &[Decider],
) -> Result<Vec<uuid::Uuid>, ProtocolError> {
    let store = read()?;
    Ok(store
        .peer(peer)
        .map(|stored| stored.ended(deciders))
        .unwrap_or_default())
}

/// The linked computers whose automations the record here lets answer prompts.
pub(in crate::host) fn answerers() -> Result<Vec<Answerer>, ProtocolError> {
    let peers = read()?.peers.into_iter();
    let answers = peers.filter(|stored| !stored.prompt_deciders.is_empty());
    Ok(answers
        .map(|stored| {
            let deciders = stored.prompt_deciders.iter();
            Answerer {
                peer: stored.peer,
                computer: stored.name().to_owned(),
                automations: deciders.map(|decider| decider.name.clone()).collect(),
            }
        })
        .collect())
}

/// Lets no automation of `peer` answer the prompts here, until a person chooses
/// this device for it again. Whether any did.
pub(in crate::host) fn stop_prompt_deciders(peer: uuid::Uuid) -> Result<bool, ProtocolError> {
    let path = trust_path()?;
    let _store = STORE.lock().unwrap_or_else(|p| p.into_inner());
    let mut store = Store::load(&path).map_err(store_failed)?;
    let mut peers = store.peers.iter_mut();
    let Some(stored) = peers.find(|stored| stored.peer == peer) else {
        return Ok(false);
    };
    let any = !stored.prompt_deciders.is_empty();
    if any || !stored.prompt_choices_let_go.is_empty() {
        stored.stop_answering();
        store.save(&path).map_err(store_failed)?;
    }
    Ok(any)
}

/// Records that `peer` may answer the prompts here with exactly `deciders`,
/// as the person asked. Only a linked computer can be allowed; any other
/// already may not. Changes nothing if the choice of any of them already ended
/// here, as when the computer was linked again meanwhile, and returns those.
pub(in crate::host) fn set_prompt_deciders(
    peer: uuid::Uuid,
    deciders: Vec<Decider>,
) -> Result<Vec<uuid::Uuid>, ProtocolError> {
    let path = trust_path()?;
    let _store = STORE.lock().unwrap_or_else(|p| p.into_inner());
    let mut store = Store::load(&path).map_err(store_failed)?;
    let Some(stored) = store.peers.iter_mut().find(|stored| stored.peer == peer) else {
        return if deciders.is_empty() {
            Ok(Vec::new())
        } else {
            Err(not_linked())
        };
    };
    let ended = stored.ended(&deciders);
    if ended.is_empty() && stored.prompt_deciders != deciders {
        stored.let_answer(deciders);
        store.save(&path).map_err(store_failed)?;
    }
    Ok(ended)
}

fn read() -> Result<Store, ProtocolError> {
    let path = trust_path()?;
    let _store = STORE.lock().unwrap_or_else(|p| p.into_inner());
    Store::load(&path).map_err(store_failed)
}

/// The linked computer a message here names for a sender of the peer lineage
/// `lineage`. One forgotten since is still another computer.
pub(in crate::host) fn computer_of(host: &SharedHost, lineage: Lineage) -> String {
    let peer = super::agent_execution::registry(host).and_then(|registry| {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .peer_of(lineage)
    });
    match (peer, store_path()) {
        (Ok(Some(peer)), Ok(path)) => computer_at(&path, peer),
        _ => ANOTHER_COMPUTER.to_owned(),
    }
}

/// What this daemon presents to carry its sessions' mail to and from a
/// device.
pub(crate) struct SignedRelay {
    /// The link it was signed with.
    pub(crate) link: LinkId,
    /// The peer the link names this computer as.
    pub(crate) peer: uuid::Uuid,
    pub(crate) proof: [u8; SECRET_BYTES],
}

/// The link by which sessions here may use `device`.
pub(crate) fn relay_link(device: &str) -> Result<LinkId, ProtocolError> {
    let path = store_path().map_err(store_failed)?;
    let _store = STORE.lock().unwrap_or_else(|p| p.into_inner());
    let store = Store::load(&path).map_err(store_failed)?;
    store.allowed(device).map(StoredLink::id)
}

/// The relay proof for `nonce` from `device` by the link `expected` alone,
/// while a person allows sessions here to use the device.
pub(crate) fn sign_relay(
    device: &str,
    expected: LinkId,
    nonce: &[u8; SECRET_BYTES],
) -> Result<SignedRelay, ProtocolError> {
    let path = store_path().map_err(store_failed)?;
    let _store = STORE.lock().unwrap_or_else(|p| p.into_inner());
    let store = Store::load(&path).map_err(store_failed)?;
    store.allowed(device)?.sign(expected, nonce)
}

/// Each link that allows sessions here to use its device, by the device.
pub(crate) fn allowed_links() -> Result<BTreeMap<String, LinkId>, String> {
    let path = store_path()?;
    let _store = STORE.lock().unwrap_or_else(|p| p.into_inner());
    Ok(Store::load(&path)?
        .links
        .iter()
        .filter(|link| link.agents_allowed)
        .map(|link| (link.device.clone(), link.id()))
        .collect())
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
