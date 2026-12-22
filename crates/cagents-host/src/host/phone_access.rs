//! The phones the person allowed on this computer; see
//! [`crate::mobile::access`].
//!
//! This daemon reads the record once, as it starts, and from then on what it
//! holds in memory is what counts: a change to the file while it runs allows
//! nobody anything, and the next change the person makes replaces it. The
//! first daemon to keep the record starts it with the phones already in
//! `authorized_keys`, each allowed what its line says, since that is all
//! there was to say so before.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};

use serde::{Deserialize, Serialize};

use super::{
    agent_execution::terminals::{Guardrail, admit_person_only},
    private_store,
    state::{ClientId, SharedHost},
};
use crate::{
    mobile::{
        access::{self, Allowed, AllowedPhone, Claim, Reply, Request},
        pairing::{AuthorizedKeys, Phone},
    },
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
};

/// The record's name in this instance's data directory.
pub(super) const FILE: &str = "phone-access.json";
const MAX_PHONES: usize = 64;

#[derive(Clone, Default, Serialize, Deserialize)]
struct Record {
    phones: BTreeMap<String, Entry>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    /// By name, those only a newer cagents knows included.
    abilities: Allowed,
}

impl Record {
    fn allowed(&self, phone: &str) -> Option<Allowed> {
        self.phones.get(phone).map(|entry| entry.abilities.clone())
    }

    /// The phones authorized before there was a record. A key with several
    /// lines gets what sshd gives it: the first one's.
    fn adopting(phones: &[Phone]) -> Self {
        let mut record = Self::default();
        for phone in phones.iter().take(MAX_PHONES) {
            // No cagents without a record wrote a line that names its phone.
            if let Claim::Unnamed(allowed) = &phone.claim {
                record
                    .phones
                    .entry(phone.key.fingerprint())
                    .or_insert(Entry {
                        abilities: allowed.clone(),
                    });
            }
        }
        record
    }
}

/// The record as this daemon opened it.
struct Open {
    path: PathBuf,
    keys: AuthorizedKeys,
    record: Record,
}

struct State {
    /// Or why no phone can be served or allowed.
    open: Result<Open, String>,
    /// Each connection that holds a phone's bridge open.
    bridges: BTreeMap<ClientId, Claim>,
    /// Those among them being closed.
    ended: BTreeSet<ClientId>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            open: Err("this daemon keeps no record of them".into()),
            bridges: BTreeMap::new(),
            ended: BTreeSet::new(),
        }
    }
}

/// Leaf-locked: nothing else is locked while this is.
#[derive(Clone, Default)]
pub(crate) struct SharedPhoneAccess(Arc<Mutex<State>>);

impl SharedPhoneAccess {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Opens the record at `path`, starting it if there is none. Without it
    /// no phone is served, and why is logged and told to whoever asks.
    pub(super) fn open(&self, path: PathBuf, keys: io::Result<AuthorizedKeys>) {
        let opened = keys
            .map_err(|error| error.to_string())
            .and_then(|keys| open(path, keys));
        self.install(opened);
    }

    fn install(&self, opened: Result<Open, String>) {
        if let Err(error) = &opened {
            tracing::warn!(%error, "phones cannot connect: which are allowed is unknown");
        }
        self.lock().open = opened;
    }

    pub(super) fn disconnect(&self, client: ClientId) {
        let mut state = self.lock();
        state.bridges.remove(&client);
        state.ended.remove(&client);
    }
}

fn open(path: PathBuf, keys: AuthorizedKeys) -> Result<Open, String> {
    let record = match private_store::load(&path)? {
        Some(record) => record,
        None => {
            let phones = keys
                .phones()
                .map_err(|error| format!("could not read {}: {error}", keys.path().display()))?;
            let record = Record::adopting(&phones);
            private_store::save(&path, &record)?;
            record
        }
    };
    Ok(Open { path, keys, record })
}

fn unusable(error: &str) -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::Internal,
        format!("cagents can't tell which phones you allowed: {error}"),
        false,
    )
}

fn invalid(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
}

/// Answers the person, or the bridge of a phone that acts for them.
pub(super) fn process(
    host: &SharedHost,
    client: ClientId,
    request: Request,
) -> Result<Reply, ProtocolError> {
    admit_person_only(host, client, Guardrail::Phones)?;
    let (reply, ended) = answer(&mut host.phone_access().lock(), client, request);
    for delivery in host.watchers().deliveries_for(&ended) {
        delivery.abort("what its phone may do changed");
    }
    reply
}

/// The answer, and the connections to close.
fn answer(
    state: &mut State,
    client: ClientId,
    request: Request,
) -> (Result<Reply, ProtocolError>, Vec<ClientId>) {
    let open = match &mut state.open {
        Ok(open) => open,
        Err(error) => return (Err(unusable(error)), Vec::new()),
    };
    match request {
        Request::List => {
            let phones = open
                .record
                .phones
                .iter()
                .map(|(phone, entry)| AllowedPhone {
                    phone: phone.clone(),
                    allowed: entry.abilities.clone(),
                })
                .collect();
            (Ok(Reply::Phones(phones)), Vec::new())
        }
        Request::Allow { phone, allowed } => {
            if !access::is_fingerprint(&phone) {
                return (
                    Err(invalid("That isn't a phone key's fingerprint")),
                    Vec::new(),
                );
            }
            if !allowed.is_well_formed() {
                return (
                    Err(invalid("That isn't something a phone can be allowed")),
                    Vec::new(),
                );
            }
            if open.record.allowed(&phone).as_ref() == Some(&allowed) {
                return (Ok(Reply::Recorded), Vec::new());
            }
            let mut next = open.record.clone();
            next.phones
                .insert(phone.clone(), Entry { abilities: allowed });
            if next.phones.len() > MAX_PHONES {
                return (
                    Err(invalid(format!(
                        "cagents keeps at most {MAX_PHONES} phones; remove one first"
                    ))),
                    Vec::new(),
                );
            }
            if let Err(error) = private_store::save(&open.path, &next) {
                return (Err(unusable(&error)), Vec::new());
            }
            open.record = next;
            (Ok(Reply::Recorded), state.end(&phone))
        }
        Request::Remove { phone } => {
            if open.record.phones.remove(&phone).is_none() {
                return (Ok(Reply::Recorded), Vec::new());
            }
            // Removed here whether or not the file can say so.
            let saved = private_store::save(&open.path, &open.record);
            let reply = saved
                .map(|()| Reply::Recorded)
                .map_err(|error| unusable(&error));
            (reply, state.end(&phone))
        }
        Request::Connect { claim } => {
            // One being closed isn't allowed again on the same connection.
            if state.ended.contains(&client) {
                return (
                    Err(refused("What this phone may do here changed.")),
                    Vec::new(),
                );
            }
            let phones = match open.keys.phones() {
                Ok(phones) => phones,
                Err(error) => {
                    let error = format!("could not read {}: {error}", open.keys.path().display());
                    return (Err(unusable(&error)), Vec::new());
                }
            };
            match access::admit(&claim, &phones, |phone| open.record.allowed(phone)) {
                Ok(allowed) => {
                    state.bridges.insert(client, claim);
                    (Ok(Reply::Connected(allowed)), Vec::new())
                }
                Err(message) => (Err(refused(message)), Vec::new()),
            }
        }
    }
}

fn refused(message: &str) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::PermissionDenied, message, false)
}

impl State {
    /// Ends the bridges that may be `phone`'s: its own, and any whose line
    /// doesn't name a phone. Those of phones still allowed connect again.
    fn end(&mut self, phone: &str) -> Vec<ClientId> {
        let ended: Vec<_> = self
            .bridges
            .iter()
            .filter(|(_, claim)| match claim {
                Claim::Phone(named) => named == phone,
                Claim::Unnamed(_) => true,
            })
            .map(|(client, _)| *client)
            .collect();
        self.ended.extend(&ended);
        self.bridges.retain(|client, _| !ended.contains(client));
        ended
    }
}

#[cfg(test)]
mod tests;
