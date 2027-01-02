//! A device's side of the relay through which a linked computer's daemon
//! carries its sessions' mail; see [`crate::device_trust::Relay`].
//!
//! A linked computer's session that sends or starts an agent here reads and
//! sends mail as its peer lineage, which no session here has. The replies
//! and `send parent` mail it gets go to its computer as soon as they are
//! left, over the connection that computer's daemon keeps watching here, as
//! this daemon's courier would hand them to a session of its own. A reply
//! waits here while its asker waits on it here; one to a session that waits
//! on it with a relayed reply goes at once, and its computer holds it for the
//! session as this one would.
//!
//! The same connection tells that computer which sessions run here; see
//! [`crate::device_trust::RelayWatch`]. It could list them already, proved
//! as one of its sessions, and learns no more of them than their
//! [`crate::device_trust::DirectoryRow`]s say.

use super::{
    Authority, Origin, Outgoing, Receipt, Sender, SharedHost, To, directory, leave_as, registry,
    wake,
};
use crate::{
    agent_execution::Lineage,
    device_trust::{
        MAX_DIRECTORY_BYTES, RELAY_WATCH, Relay, RelayNews, RelayReply, RelayWatch, RelayedMail,
        peer_lineage,
    },
    host::{client::agent_acceptance_refusal, device_trust as trust, state::ClientId},
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
};
use std::{
    path::Path,
    time::{Duration, Instant},
};

/// How much mail one answer to a watch carries, leaving the rest of a frame
/// for its envelope: the rest waits for the next.
const WATCH_BYTES: usize = crate::terminal_ipc::MAX_FRAME_BYTES / 2;

/// The list of the sessions here goes with it in one frame.
const _: () = assert!(WATCH_BYTES + MAX_DIRECTORY_BYTES < crate::terminal_ipc::MAX_FRAME_BYTES);

/// The most sessions a watch may refuse mail for: more than a linked
/// computer could have used this device with in any reasonable while.
const MAX_REFUSED: usize = 4096;

/// The least time between two lists of the sessions here that one computer
/// is given: a busy device's sessions change many times a second.
const DIRECTORY_PACE: Duration = Duration::from_secs(2);

/// The most of a relayed sender's title kept.
const TITLE_CHARS: usize = 256;

fn denied(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::PermissionDenied, message, false)
}

fn invalid(error: impl ToString) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, error.to_string(), false)
}

pub(in crate::host) fn serve(
    host: &SharedHost,
    client: ClientId,
    request: Relay,
) -> Result<RelayReply, ProtocolError> {
    serve_at(&trust::trust_path()?, host, client, request)
}

/// The peer `client` relays for, while it may.
pub(in crate::host) fn relaying(
    host: &SharedHost,
    client: ClientId,
) -> Result<uuid::Uuid, ProtocolError> {
    let peers = host.peers().lock();
    match peers.relay_peer(client) {
        Some(peer) => Ok(peer),
        None if peers.relays(client) => Err(denied(trust::ended())),
        None => Err(denied(
            "Prove this connection with a relay proof before relaying mail",
        )),
    }
}

/// [`serve`] with this daemon's links and peers kept at `trust`.
pub(in crate::host) fn serve_at(
    trust: &Path,
    host: &SharedHost,
    client: ClientId,
    request: Relay,
) -> Result<RelayReply, ProtocolError> {
    if let Relay::Authenticate { peer, proof } = request {
        trust::authenticate_relay_at(trust, host, client, peer, &proof)?;
        return Ok(RelayReply::Authenticated);
    }
    let peer = relaying(host, client)?;
    match request {
        Relay::Authenticate { .. } => unreachable!("answered above"),
        Relay::Watch { refused } => {
            watch(host, client, peer, &refused, None).map(|news| RelayReply::Mail(news.mail))
        }
        Relay::Acknowledge { lineage, ids } => {
            let receipt = Receipt { ids };
            receipt.validate().map_err(invalid)?;
            let lineage = linked(host, peer, lineage)?;
            let registry = registry(host).map_err(invalid)?;
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .acknowledge_messages(Some(lineage), None, &receipt, super::super::now())
                .map_err(agent_acceptance_refusal)?;
            wake(host);
            Ok(RelayReply::Acknowledged)
        }
        Relay::Reply {
            id,
            lineage,
            title,
            reply_to,
            body,
            wait_ms,
        } => {
            let outgoing = Outgoing {
                to: To::Sender(reply_to.to_string()),
                body,
                wait_ms,
            };
            outgoing.validate().map_err(invalid)?;
            // The linked computer's session answers as the lineage it reads
            // and sends mail as here, named as its link names that computer.
            let (delivery, _, _) = leave_as(
                host,
                &Authority::default(),
                Sender {
                    origin: Origin::Child {
                        parent: linked(host, peer, lineage)?,
                    },
                    session: None,
                    title: title.map(|title| title.chars().take(TITLE_CHARS).collect()),
                    device: Some(trust::computer_at(trust, peer)),
                    id: Some(id),
                    asks: false,
                },
                outgoing,
            )
            .map_err(agent_acceptance_refusal)?;
            wake(host);
            Ok(RelayReply::Replied {
                reach: delivery.sent.reach.into(),
                waits: delivery.sent.message.wait_until_ms.is_some(),
            })
        }
    }
}

/// The lineage here of `peer`'s session of `lineage` there, which it proved
/// with a session's own proof: a relay acts only for those.
fn linked(host: &SharedHost, peer: uuid::Uuid, lineage: Lineage) -> Result<Lineage, ProtocolError> {
    let here = peer_lineage(peer, lineage);
    let proved = registry(host)
        .map_err(invalid)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .peer_of(here)
        .map_err(invalid)?;
    (proved == Some(peer))
        .then_some(here)
        .ok_or_else(|| denied("No session of that computer has used this device"))
}

/// Answers a [`RelayWatch`] of a connection proved with
/// [`Relay::Authenticate`]. Only with `rests` is it told what waking each
/// session costs, or that this changed.
pub(in crate::host) fn serve_watch(
    host: &SharedHost,
    client: ClientId,
    RelayWatch { refused, seen }: RelayWatch,
    rests: bool,
) -> Result<RelayNews, ProtocolError> {
    let peer = relaying(host, client)?;
    watch(
        host,
        client,
        peer,
        &refused,
        Some(Listing {
            seen,
            compared: None,
            rests,
        }),
    )
}

/// What a computer that lists the sessions here holds of them.
struct Listing {
    seen: Option<[u8; 32]>,
    /// The sessions' generation when they were last compared with `seen`.
    compared: Option<u64>,
    /// Whether it is told what waking each costs.
    rests: bool,
}

/// The mail waiting here for `peer`'s sessions but those `refused`, as soon
/// as there is any, or none after [`RELAY_WATCH`], when the daemon begins to
/// stop, or when the relay ends. With `listing`, the sessions here end the
/// wait too once they differ from it, no more often than [`DIRECTORY_PACE`].
/// Mail never waits for that, and they go with it once they are due, however
/// steadily mail comes.
fn watch(
    host: &SharedHost,
    client: ClientId,
    peer: uuid::Uuid,
    refused: &[Lineage],
    mut listing: Option<Listing>,
) -> Result<RelayNews, ProtocolError> {
    if refused.len() > MAX_REFUSED {
        return Err(invalid("A watch names too many sessions"));
    }
    let registry = registry(host).map_err(invalid)?;
    let posted = host.mail_posted().clone();
    let deadline = Instant::now() + RELAY_WATCH;
    loop {
        // Read before looking, so mail left meanwhile ends the wait below.
        let seen = posted.generations();
        relaying(host, client)?;
        // Refused rather than answered, so the linked computer waits before
        // asking again instead of asking a stopping daemon at once.
        if host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .shutting_down()
        {
            return Err(ProtocolError::daemon_shutdown_committed());
        }
        let now = super::super::now();
        let (mail, held_until) = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            (
                waiting(&registry, peer, refused, now)?,
                registry.relay_held_until(peer, now).map_err(invalid)?,
            )
        };
        // When the sessions changed since they were compared, or were not
        // yet, that is due.
        let mut due = None;
        let mut directory = None;
        if let Some(listing) = &mut listing
            && listing.compared != Some(seen.sessions)
        {
            let turn = host
                .peers()
                .lock()
                .take_listing_turn(peer, Instant::now(), DIRECTORY_PACE);
            match turn {
                Err(at) => due = Some(at),
                Ok(()) => {
                    let listed = directory::relayed(host, peer, listing.rests);
                    let began_failing = host
                        .peers()
                        .lock()
                        .listing_began_failing(peer, listed.is_err());
                    match listed {
                        Ok(listed) => {
                            listing.compared = Some(seen.sessions);
                            directory = (listing.seen != Some(listed.digest)).then_some(listed);
                        }
                        // Its mail still goes, and the list is tried again.
                        Err(error) => {
                            if began_failing {
                                tracing::warn!(%error, "cannot list the sessions here for a linked computer");
                            }
                            due = Some(Instant::now() + DIRECTORY_PACE);
                        }
                    }
                    // The peer may have been forgotten while they were
                    // listed.
                    relaying(host, client)?;
                }
            }
        }
        if !mail.is_empty() || directory.is_some() || Instant::now() >= deadline {
            return Ok(RelayNews { mail, directory });
        }
        // A reply held for an asker here goes once the asker stops waiting.
        let until = held_until.map_or(deadline, |until| {
            deadline.min(Instant::now() + Duration::from_millis(until.saturating_sub(now)))
        });
        match due {
            // Further changes to the sessions say nothing new before then.
            Some(due) => posted.wait_past(seen.mail, until.min(due)),
            None if listing.is_some() => posted.wait_past_either(seen, until),
            None => posted.wait_past(seen.mail, until),
        }
    }
}

/// The mail now waiting for `peer`'s sessions but those `refused`, oldest
/// first, as much as one answer carries.
fn waiting(
    registry: &crate::host::model::Registry,
    peer: uuid::Uuid,
    refused: &[Lineage],
    now: u64,
) -> Result<Vec<RelayedMail>, ProtocolError> {
    let mut mail = Vec::new();
    let mut bytes = 0;
    for (remote, message) in registry.relayable(peer, refused, now).map_err(invalid)? {
        bytes += message.body.len() + message.from.title.as_ref().map_or(0, String::len) + 128;
        if bytes > WATCH_BYTES && !mail.is_empty() {
            break;
        }
        mail.push(RelayedMail {
            lineage: remote,
            id: message.id,
            sender_lineage: message.from.lineage,
            sender_title: message.from.title,
            reply_to: message.reply_to,
            body: message.body,
            waiting_ms: message
                .wait_until_ms
                .map(|until| until.saturating_sub(now))
                .filter(|&left| left > 0),
        });
    }
    Ok(mail)
}
