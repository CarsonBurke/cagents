//! How a session on this computer may drive agents on a linked device.
//!
//! A person links a device once: this computer's daemon and the device's
//! daemon then share a key that names this computer as a peer. Whether sessions
//! here may use the device is a separate grant, which only a person sets.
//!
//! A session never carries its own capability to the device. For each
//! connection, the device sends a nonce, this computer's daemon signs it for
//! the caller's live session lineage when the grant allows, and the device then
//! issues a capability for that peer lineage on that connection. The
//! capability lapses after [`CAPABILITY_LIFETIME`] unless the connection proves
//! itself again, which the CLI does every [`CAPABILITY_RENEWAL`], so denying
//! agents, unlinking, ending the session or lowering its mode reaches a
//! connection that is already open: the device ends it, or holds it to the
//! lower ceiling this computer vouches for next. Forgetting or re-keying a
//! peer on the device ends that peer's connections at once. On the device that
//! capability has a session's scope: through
//! cagents requests it reaches its own children and terminals, listings and
//! messaging, never accounts, lifecycle, installs or device links. Like a
//! session there, a terminal it starts runs commands as the device's user.

use serde::{Deserialize, Serialize};

use crate::agent_execution::Lineage;

mod directory;
pub use directory::{
    DeviceSessions, DirectoryRow, ElsewhereRow, MAX_DIRECTORY_BYTES, MAX_ROWS, RelayDirectory,
    RelayNews, RelayWatch, RowCache, RowCacheBasis, RowContext, RowOwner, RowRest, RowState,
    Sessions, SessionsReply, SessionsReplyV2, SessionsV2, plain_line,
};

/// The bytes of a link key, a nonce and a proof.
pub const SECRET_BYTES: usize = 32;

/// How long a device capability lasts after its connection's latest proof.
/// It bounds how long a connection keeps access that this computer has since
/// stopped vouching for.
pub const CAPABILITY_LIFETIME: std::time::Duration = std::time::Duration::from_secs(30);

/// How soon after a proof the CLI proves its connection again: half the
/// lifetime, leaving the other half for the round trips.
pub const CAPABILITY_RENEWAL: std::time::Duration = std::time::Duration::from_secs(15);

/// The secret two daemons share for one link. It never appears in
/// `devices.json`, diagnostics or a public reply.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LinkKey([u8; SECRET_BYTES]);

impl std::fmt::Debug for LinkKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LinkKey(<redacted>)")
    }
}

impl LinkKey {
    /// A fresh key from the kernel's random pool.
    pub fn generate() -> std::io::Result<Self> {
        let mut key = [0; SECRET_BYTES];
        crate::fs_safety::fill_random(&mut key)?;
        Ok(Self(key))
    }

    #[cfg(any(test, feature = "host"))]
    pub fn from_bytes(bytes: [u8; SECRET_BYTES]) -> Self {
        Self(bytes)
    }

    #[cfg(feature = "host")]
    pub fn bytes(&self) -> &[u8; SECRET_BYTES] {
        &self.0
    }
}

/// Tells a link from the one a person replaces it with, which has another
/// key though it may name the same device and peer. It gives nothing of the
/// key away.
#[cfg(feature = "host")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkId([u8; SECRET_BYTES]);

#[cfg(feature = "host")]
impl LinkId {
    pub fn of(peer: uuid::Uuid, key: &LinkKey) -> Self {
        use sha2::Digest;
        let mut digest = sha2::Sha256::new();
        digest.update(b"cagents device link v1\0");
        digest.update(peer.as_bytes());
        digest.update(key.bytes());
        Self(digest.finalize().into())
    }
}

/// What a person, or the CLI on their behalf, asks of a daemon's links and
/// peers. A daemon answers only connections that act for the user.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// This computer's links, without their keys.
    Links,
    /// Records the link to `device`, replacing any earlier one.
    SaveLink {
        device: String,
        peer: uuid::Uuid,
        key: LinkKey,
        agents_allowed: bool,
    },
    /// Allows or stops sessions on this computer using `device`.
    SetAgentsAllowed { device: String, allowed: bool },
    /// Forgets the link to `device`. Sessions here can no longer use it.
    RemoveLink { device: String },
    /// On the device: accepts `peer` as a linked computer, replacing its
    /// key if it was linked before.
    RegisterPeer {
        peer: uuid::Uuid,
        label: String,
        key: LinkKey,
    },
    /// On the device: forgets a linked computer.
    ForgetPeer { peer: uuid::Uuid },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Links(Vec<LinkStatus>),
    /// The link saved, and the peer it replaced, which the device should
    /// forget.
    Saved {
        replaced: Option<uuid::Uuid>,
    },
    Updated,
    /// The removed link's peer, if there was one.
    Removed {
        peer: Option<uuid::Uuid>,
    },
    Registered,
    Forgotten {
        existed: bool,
    },
}

/// One link as `cagents device list` shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkStatus {
    pub device: String,
    pub peer: uuid::Uuid,
    pub agents_allowed: bool,
    /// Unix seconds.
    pub linked_at: u64,
}

/// What this computer's daemon vouches for about the session it signs for.
/// The device acts for it only within both.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    /// The session's lineage on this computer.
    pub lineage: Lineage,
    /// The most the session may give the agents it starts, or approve for
    /// them, as on this computer.
    pub ceiling: crate::agent_execution::permission::StatedCeiling,
}

/// What this computer's daemon signs for a session: the device's nonce, the
/// peer the link names this computer as, and the session's claim.
#[cfg(feature = "host")]
pub fn proof(
    key: &LinkKey,
    nonce: &[u8; SECRET_BYTES],
    peer: uuid::Uuid,
    claim: &Claim,
) -> [u8; SECRET_BYTES] {
    use hmac::Mac;
    mac(key, nonce, peer, claim).finalize().into_bytes().into()
}

#[cfg(feature = "host")]
fn mac(
    key: &LinkKey,
    nonce: &[u8; SECRET_BYTES],
    peer: uuid::Uuid,
    claim: &Claim,
) -> hmac::Hmac<sha2::Sha256> {
    use hmac::{KeyInit, Mac};
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(key.bytes())
        .expect("HMAC accepts a key of any length");
    let ceiling = claim.ceiling.signed_bytes();
    mac.update(b"cagents device proof v1\0");
    mac.update(nonce);
    mac.update(peer.as_bytes());
    mac.update(claim.lineage.0.as_uuid().as_bytes());
    mac.update(&(ceiling.len() as u64).to_be_bytes());
    mac.update(&ceiling);
    mac
}

/// Whether `proof` is what [`proof`] signs, compared in constant time.
#[cfg(feature = "host")]
pub fn verify(
    key: &LinkKey,
    nonce: &[u8; SECRET_BYTES],
    peer: uuid::Uuid,
    claim: &Claim,
    proof: &[u8; SECRET_BYTES],
) -> bool {
    use hmac::Mac;
    mac(key, nonce, peer, claim).verify_slice(proof).is_ok()
}

/// What this computer's daemon signs to carry its sessions' mail to and
/// from a device: the device's nonce and the peer the link names this
/// computer as. Its domain differs from a session's [`proof`], so neither
/// can stand for the other.
#[cfg(feature = "host")]
pub fn relay_proof(
    key: &LinkKey,
    nonce: &[u8; SECRET_BYTES],
    peer: uuid::Uuid,
) -> [u8; SECRET_BYTES] {
    use hmac::Mac;
    relay_mac(key, nonce, peer).finalize().into_bytes().into()
}

#[cfg(feature = "host")]
fn relay_mac(
    key: &LinkKey,
    nonce: &[u8; SECRET_BYTES],
    peer: uuid::Uuid,
) -> hmac::Hmac<sha2::Sha256> {
    use hmac::{KeyInit, Mac};
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(key.bytes())
        .expect("HMAC accepts a key of any length");
    mac.update(b"cagents device relay v1\0");
    mac.update(nonce);
    mac.update(peer.as_bytes());
    mac
}

/// Whether `proof` is what [`relay_proof`] signs, compared in constant time.
#[cfg(feature = "host")]
pub fn verify_relay(
    key: &LinkKey,
    nonce: &[u8; SECRET_BYTES],
    peer: uuid::Uuid,
    proof: &[u8; SECRET_BYTES],
) -> bool {
    use hmac::Mac;
    relay_mac(key, nonce, peer).verify_slice(proof).is_ok()
}

/// The longest a device holds a [`Relay::Watch`] with no mail to give before
/// answering with none, so a connection that died, as across a computer's
/// sleep, is found out and made again.
pub const RELAY_WATCH: std::time::Duration = std::time::Duration::from_secs(120);

/// How a linked computer's daemon carries its sessions' mail on a device to
/// them, through the `device.relay.v1` capability, as a device's own courier
/// carries mail to its own sessions.
///
/// A session that proves itself to the device has a peer lineage there, and
/// the device records which of the computer's lineages it is. Mail left for it
/// there goes to that computer: the computer's daemon keeps a connection open
/// that proves itself with [`Relay::Authenticate`] and from then on may only
/// relay, and be told which sessions the device has ([`RelayWatch`]), until
/// it closes or the computer is forgotten. It
/// [`Relay::Watch`]es for that mail, keeps what it is given, and only then
/// [`Relay::Acknowledge`]s it, so mail lost on the way is given again and
/// mail kept twice is kept once. Its sessions answer with [`Relay::Reply`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Relay {
    /// Presents [`relay_proof`] for the connection's last peer challenge.
    Authenticate {
        peer: uuid::Uuid,
        proof: [u8; SECRET_BYTES],
    },
    /// The mail waiting on the device for the computer's sessions, given as
    /// soon as there is any, or none after [`RELAY_WATCH`]. A reply to a
    /// session that waits on it with a relayed reply is given too: its
    /// computer holds it for the session.
    Watch {
        /// The computer's sessions that take no mail now, because as much
        /// waits for them there as may, or as far as the computer knows they
        /// never used the device; theirs waits on the device for a later
        /// watch.
        refused: Vec<Lineage>,
    },
    /// Marks mail given for `lineage` as received, once the computer has
    /// kept it.
    Acknowledge {
        lineage: Lineage,
        ids: Vec<crate::model::MessageId>,
    },
    /// Answers `reply_to`, a message `lineage` received from the device, as
    /// `cagents reply` would there. The reply keeps the `id` the computer
    /// gave it, so one relayed again is kept once.
    Reply {
        id: crate::model::MessageId,
        lineage: Lineage,
        /// The replying session's title on the computer.
        title: Option<String>,
        reply_to: crate::model::MessageId,
        body: String,
        /// How long the replying session waits for an answer, as with
        /// `cagents reply --wait`.
        wait_ms: Option<u64>,
    },
}

/// How a relayed reply reaches its recipient on the device. Frozen for
/// `device.relay.v1`: new mailbox [`crate::agent_execution::mailbox::Reach`]
/// variants must map onto these four rather than adding a variant here,
/// because postcard encodes unit enum variants by position.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelayReach {
    Conversation,
    Inbox,
    Offline,
    Hooked,
}

impl From<crate::agent_execution::mailbox::Reach> for RelayReach {
    fn from(reach: crate::agent_execution::mailbox::Reach) -> Self {
        use crate::agent_execution::mailbox::Reach;
        match reach {
            Reach::Conversation => Self::Conversation,
            Reach::Inbox => Self::Inbox,
            Reach::Offline => Self::Offline,
            Reach::Hooked => Self::Hooked,
        }
    }
}

impl From<RelayReach> for crate::agent_execution::mailbox::Reach {
    fn from(reach: RelayReach) -> Self {
        match reach {
            RelayReach::Conversation => Self::Conversation,
            RelayReach::Inbox => Self::Inbox,
            RelayReach::Offline => Self::Offline,
            RelayReach::Hooked => Self::Hooked,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelayReply {
    Authenticated,
    Mail(Vec<RelayedMail>),
    Acknowledged,
    /// How the reply reaches its recipient on the device, and whether its
    /// sender may wait for an answer: not when no one there can answer
    /// before a session starts or a usage limit resets.
    Replied {
        reach: RelayReach,
        waits: bool,
    },
}

/// One message waiting on the device for a linked computer's session. Its
/// layout is the relay's own, independent of the mailbox's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayedMail {
    /// The linked computer's lineage the message is for.
    pub lineage: Lineage,
    pub id: crate::model::MessageId,
    /// The sending session on the device, if a session sent it.
    pub sender_lineage: Option<Lineage>,
    pub sender_title: Option<String>,
    /// The message on the device it answers.
    pub reply_to: Option<crate::model::MessageId>,
    pub body: String,
    /// How much longer, in milliseconds, the sender waits for the reply. A
    /// duration rather than a time, so neither computer's clock matters.
    pub waiting_ms: Option<u64>,
}

/// Requests this computer's current mail-relay state for each device whose
/// agents are allowed (`device.relay_status.v1`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayStatuses;

/// This computer's current mail-relay link state for one saved device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRelayStatus {
    pub device: String,
    pub state: RelayState,
}

/// Whether this computer's daemon is currently relaying mail from a linked
/// device, reconnecting after a failure, or waiting for the device to update
/// to a version with relay support.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelayState {
    Connecting,
    Connected,
    BackingOff { reason: String },
    NeedsUpdate,
}

/// The lineage a peer's session has on the device. It is derived from both,
/// so no peer can name a lineage of the device's own or of another peer.
pub fn peer_lineage(peer: uuid::Uuid, lineage: Lineage) -> Lineage {
    use sha2::Digest;
    let mut digest = sha2::Sha256::new();
    digest.update(b"cagents peer lineage v1\0");
    digest.update(peer.as_bytes());
    digest.update(lineage.0.as_uuid().as_bytes());
    let hash = digest.finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash[..16]);
    Lineage(crate::model::TerminalId::from_uuid(
        uuid::Builder::from_custom_bytes(bytes).into_uuid(),
    ))
}

/// Whether `lineage` is one [`peer_lineage`] made, whether or not its
/// computer is still linked. A lineage of this computer's is the ID of its
/// first session, which is a random UUID and so of another version. The ID of
/// a later one, such as a recovered terminal's, can be of any: ask only of a
/// lineage.
pub fn is_peer_lineage(lineage: Lineage) -> bool {
    let id = lineage.0.as_uuid();
    id.get_version() == Some(uuid::Version::Custom) && id.get_variant() == uuid::Variant::RFC4122
}

/// What a person asked to allow agents on a device agrees to besides.
const ALLOWING: &str = "That also lets agents here list the chats and terminals running there, whose titles can quote a first prompt.";

/// The refusal a session gets when this computer has no link to `device`.
pub fn unlinked(device: &str) -> String {
    format!(
        "{device} is not linked to this computer, so sessions here cannot use it. The person, or an agent with Full approvals, can link it with `cagents device link {device} --allow-agents`. {ALLOWING}"
    )
}

/// The refusal a session gets when a person has not allowed agents on `device`.
pub fn not_allowed(device: &str) -> String {
    format!(
        "Agents on this computer are not allowed to use {device}. The person, or an agent with Full approvals, can allow it with `cagents device allow-agents {device}`. {ALLOWING}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lineage() -> Lineage {
        Lineage(crate::model::TerminalId::new())
    }

    #[test]
    fn a_peer_lineage_is_distinct_per_peer_and_stable() {
        let session = lineage();
        let (first, second) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        assert_eq!(peer_lineage(first, session), peer_lineage(first, session));
        assert_ne!(peer_lineage(first, session), peer_lineage(second, session));
        assert_ne!(peer_lineage(first, session), session);
        assert!(is_peer_lineage(peer_lineage(first, session)));
        assert!(!is_peer_lineage(session));
    }

    #[test]
    fn a_key_never_prints() {
        let key = LinkKey::from_bytes([7; SECRET_BYTES]);
        assert_eq!(format!("{key:?}"), "LinkKey(<redacted>)");
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_link_is_told_from_one_with_another_key_or_peer() {
        let key = |byte| LinkKey::from_bytes([byte; SECRET_BYTES]);
        let (peer, other) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        assert_eq!(LinkId::of(peer, &key(1)), LinkId::of(peer, &key(1)));
        assert_ne!(LinkId::of(peer, &key(1)), LinkId::of(peer, &key(2)));
        assert_ne!(LinkId::of(peer, &key(1)), LinkId::of(other, &key(1)));
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_relay_proof_binds_its_key_nonce_and_peer_and_is_no_sessions_proof() {
        let key = LinkKey::from_bytes([1; SECRET_BYTES]);
        let (nonce, peer) = ([2; SECRET_BYTES], uuid::Uuid::new_v4());
        let signed = relay_proof(&key, &nonce, peer);
        assert!(verify_relay(&key, &nonce, peer, &signed));
        assert!(!verify_relay(
            &LinkKey::from_bytes([9; SECRET_BYTES]),
            &nonce,
            peer,
            &signed
        ));
        assert!(!verify_relay(&key, &[3; SECRET_BYTES], peer, &signed));
        assert!(!verify_relay(&key, &nonce, uuid::Uuid::new_v4(), &signed));
        // Neither proof stands for the other.
        let claim = Claim {
            lineage: lineage(),
            ceiling: crate::agent_execution::permission::StatedCeiling {
                provider: None,
                mode: None,
            },
        };
        assert!(!verify(&key, &nonce, peer, &claim, &signed));
        assert!(!verify_relay(
            &key,
            &nonce,
            peer,
            &proof(&key, &nonce, peer, &claim)
        ));
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_proof_binds_its_key_nonce_peer_lineage_and_ceiling() {
        use crate::agent::Provider;
        use crate::agent_execution::permission::StatedCeiling;
        let claim = |lineage, mode: &str| Claim {
            lineage,
            ceiling: StatedCeiling {
                provider: Some(Provider::Claude),
                mode: Some(mode.into()),
            },
        };
        let key = LinkKey::from_bytes([1; SECRET_BYTES]);
        let nonce = [2; SECRET_BYTES];
        let (peer, session) = (uuid::Uuid::new_v4(), lineage());
        let signed_claim = claim(session, "default");
        let signed = proof(&key, &nonce, peer, &signed_claim);
        assert!(verify(&key, &nonce, peer, &signed_claim, &signed));
        assert!(!verify(
            &LinkKey::from_bytes([9; SECRET_BYTES]),
            &nonce,
            peer,
            &signed_claim,
            &signed
        ));
        assert!(!verify(
            &key,
            &[3; SECRET_BYTES],
            peer,
            &signed_claim,
            &signed
        ));
        assert!(!verify(
            &key,
            &nonce,
            uuid::Uuid::new_v4(),
            &signed_claim,
            &signed
        ));
        assert!(!verify(
            &key,
            &nonce,
            peer,
            &claim(lineage(), "default"),
            &signed
        ));
        // Whoever relays the proof cannot raise the session's ceiling.
        assert!(!verify(
            &key,
            &nonce,
            peer,
            &claim(session, "bypassPermissions"),
            &signed
        ));
        let mut unknown = signed_claim.clone();
        unknown.ceiling.mode = None;
        assert!(!verify(&key, &nonce, peer, &unknown, &signed));
    }
}
