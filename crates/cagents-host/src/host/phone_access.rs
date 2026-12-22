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
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use serde::{Deserialize, Serialize};

use super::{
    agent_execution::terminals::{Guardrail, admit_person_only},
    private_store::{self, LoadError},
    state::{ClientId, SharedHost},
};
use crate::{
    mobile::{
        access::{self, Ability, Allowed, AllowedPhone, Claim, Reply, Request},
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

/// Where the record is kept, and the lines it is about.
#[derive(Clone)]
struct Source {
    path: PathBuf,
    keys: AuthorizedKeys,
}

impl Source {
    fn load(&self) -> Result<Record, String> {
        self.load_saving(private_store::save)
    }

    /// Loads the record, having `save` keep the one it starts.
    fn load_saving(
        &self,
        save: impl FnOnce(&Path, &Record) -> Result<(), String>,
    ) -> Result<Record, String> {
        let Self { path, keys } = self;
        let record = match private_store::load(path) {
            Ok(Some(record)) => return Ok(record),
            Ok(None) => {
                let phones = keys.phones().map_err(|error| {
                    format!("could not read {}: {error}", keys.path().display())
                })?;
                Record::adopting(&phones)
            }
            // Which phones it allowed is lost, so none is until the person
            // allows it again. The damaged file stays until the empty record
            // takes its place: with no file at all, a daemon would start from
            // `authorized_keys` as the first one did.
            Err(LoadError::Damaged(error)) => {
                let aside = path.with_extension("damaged.json");
                private_store::keep_copy(path, &aside)
                    .map_err(|cause| format!("{error}, and could not be set aside: {cause}"))?;
                tracing::warn!(%error, aside = %aside.display(), "phones must be allowed again");
                Record::default()
            }
            Err(LoadError::Unread(error)) => return Err(error),
        };
        save(path, &record)?;
        Ok(record)
    }
}

struct State {
    /// Or why there is nowhere to keep it.
    source: Result<Source, String>,
    /// Or why it is unknown, which is looked into again when someone asks.
    record: Result<Record, String>,
    /// Whether the file may not say what `record` does.
    unsaved: bool,
    /// Each connection that serves a phone: the one that holds its bridge
    /// open, and its terminals'.
    bridges: BTreeMap<ClientId, Bridge>,
    /// Those among them being closed.
    ended: BTreeSet<ClientId>,
}

struct Bridge {
    claim: Claim,
    /// What its phone may do for as long as the connection is open: changing
    /// that closes it. `None` until its claim is answered, and when that was
    /// refused.
    allowed: Option<Allowed>,
}

impl Default for State {
    fn default() -> Self {
        let error = "this cagents service has no saved state to keep it in".to_owned();
        Self {
            source: Err(error.clone()),
            record: Err(error),
            unsaved: false,
            bridges: BTreeMap::new(),
            ended: BTreeSet::new(),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct SharedPhoneAccess {
    /// Held across a change to the record or a reading of it, with the disk
    /// work that takes. Taken before `state`.
    changing: Arc<Mutex<()>>,
    /// Held only for what is in memory, and with nothing else locked after
    /// it: a client disconnects with the host locked.
    state: Arc<Mutex<State>>,
}

impl SharedPhoneAccess {
    fn changing(&self) -> MutexGuard<'_, ()> {
        self.changing.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Opens the record at `path`, starting it if there is none. Without it
    /// no phone is served, and why is logged and told to whoever asks.
    pub(super) fn open(&self, path: PathBuf, keys: io::Result<AuthorizedKeys>) {
        let source = keys
            .map(|keys| Source { path, keys })
            .map_err(|error| error.to_string());
        self.state().source = source;
        self.load(&self.changing());
    }

    fn load(&self, _changing: &MutexGuard<'_, ()>) {
        let source = self.state().source.clone();
        let record = source.and_then(|source| source.load());
        if let Err(error) = &record {
            tracing::warn!(%error, "phones cannot connect: which are allowed is unknown");
        }
        let mut state = self.state();
        state.record = record;
        state.unsaved = false;
    }

    /// Tries again to read a record that couldn't be.
    fn recover(&self, changing: &MutexGuard<'_, ()>) {
        if self.state().record.is_err() {
            self.load(changing);
        }
    }

    pub(super) fn disconnect(&self, client: ClientId) {
        let mut state = self.state();
        state.bridges.remove(&client);
        state.ended.remove(&client);
    }

    /// Answers `request`, having `end` close the connections it ends.
    fn answer(
        &self,
        client: ClientId,
        request: Request,
        end: impl FnOnce(Vec<ClientId>),
    ) -> Result<Reply, ProtocolError> {
        match request {
            Request::List => {
                if self.state().record.is_err() {
                    self.recover(&self.changing());
                }
                let state = self.state();
                let record = state.record.as_ref().map_err(|error| unusable(error))?;
                let phones = record
                    .phones
                    .iter()
                    .map(|(phone, entry)| AllowedPhone {
                        phone: phone.clone(),
                        allowed: entry.abilities.clone(),
                    })
                    .collect();
                Ok(Reply::Phones(phones))
            }
            Request::Allow { phone, allowed } => {
                if !access::is_fingerprint(&phone) {
                    return Err(invalid("That isn't a phone key's fingerprint"));
                }
                if !allowed.is_well_formed() {
                    return Err(invalid("That isn't something a phone can be allowed"));
                }
                self.change(&phone, Some(allowed), end)
            }
            Request::Remove { phone } => self.change(&phone, None, end),
            Request::Connect { claim } => self.connect(client, claim),
        }
    }

    /// Has `phone` allowed exactly `allowed`. What it takes away is gone
    /// whether or not the file can say so; what it gives is given only once
    /// the file says so.
    fn change(
        &self,
        phone: &str,
        allowed: Option<Allowed>,
        end: impl FnOnce(Vec<ClientId>),
    ) -> Result<Reply, ProtocolError> {
        let changing = self.changing();
        self.recover(&changing);
        let (path, next, gives) = {
            let mut state = self.state();
            let state = &mut *state;
            let source = state.source.as_ref().map_err(|error| unusable(error))?;
            let record = state.record.as_mut().map_err(|error| unusable(error))?;
            let before = record.allowed(phone);
            if before == allowed && !state.unsaved {
                return Ok(Reply::Recorded);
            }
            let gives = match (&before, &allowed) {
                (_, None) => false,
                (None, Some(_)) => true,
                (Some(before), Some(allowed)) => !before.includes(allowed),
            };
            let mut next = record.clone();
            match &allowed {
                Some(allowed) => next.phones.insert(
                    phone.to_owned(),
                    Entry {
                        abilities: allowed.clone(),
                    },
                ),
                None => next.phones.remove(phone),
            };
            if next.phones.len() > MAX_PHONES {
                return Err(invalid(format!(
                    "cagents keeps at most {MAX_PHONES} phones; remove one first"
                )));
            }
            let path = source.path.clone();
            if !gives {
                *record = next.clone();
            }
            // Until the save below says otherwise.
            state.unsaved = true;
            (path, next, gives)
        };
        // The connections of a phone allowed less go before the disk work.
        let mut end = Some(end);
        let mut end_bridges = || {
            let ended = self.state().end(phone);
            if let Some(end) = end.take() {
                end(ended);
            }
        };
        if !gives {
            end_bridges();
        }
        private_store::save(&path, &next).map_err(|error| unsaved(gives, &error))?;
        {
            let mut state = self.state();
            state.unsaved = false;
            if gives {
                state.record = Ok(next);
            }
        }
        if gives {
            end_bridges();
        }
        Ok(Reply::Recorded)
    }

    fn connect(&self, client: ClientId, claim: Claim) -> Result<Reply, ProtocolError> {
        {
            // It is a phone's from here on, whatever the answer.
            let mut state = self.state();
            if !state.ended.contains(&client) {
                let claim = claim.clone();
                let bridge = Bridge {
                    claim,
                    allowed: None,
                };
                state.bridges.insert(client, bridge);
            }
        }
        if self.state().record.is_err() {
            self.recover(&self.changing());
        }
        let Source { keys, .. } = self
            .state()
            .source
            .clone()
            .map_err(|error| unusable(&error))?;
        let phones = keys.phones().map_err(|error| {
            unusable(&format!(
                "could not read {}: {error}",
                keys.path().display()
            ))
        })?;
        let mut state = self.state();
        // One being closed isn't allowed again on the same connection.
        if state.ended.contains(&client) {
            return Err(refused("What this phone may do here changed."));
        }
        let record = state.record.as_ref().map_err(|error| unusable(error))?;
        let allowed =
            access::admit(&claim, &phones, |phone| record.allowed(phone)).map_err(refused)?;
        let bridge = Bridge {
            claim,
            allowed: Some(allowed.clone()),
        };
        state.bridges.insert(client, bridge);
        Ok(Reply::Connected(allowed))
    }

    /// Refuses `client` a terminal's input when it serves a phone that may
    /// not type. One being closed types nothing more, whatever it could.
    pub(super) fn admit_typing(&self, client: ClientId) -> Result<(), ProtocolError> {
        let state = self.state();
        if state.ended.contains(&client) {
            return Err(refused("What this phone may do here changed."));
        }
        match state.bridges.get(&client) {
            Some(bridge)
                if !bridge
                    .allowed
                    .as_ref()
                    .is_some_and(|allowed| allowed.allows(Ability::TypeInTerminals)) =>
            {
                Err(refused(
                    "This phone isn't allowed to type into terminals on this computer. Allow it \
                     from the phone menu in cagents there.",
                ))
            }
            _ => Ok(()),
        }
    }
}

fn unusable(error: &str) -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::Internal,
        format!("cagents can't tell which phones you allowed: {error}"),
        false,
    )
}

/// Why a change wasn't kept, and what it did all the same: see
/// [`SharedPhoneAccess::change`].
fn unsaved(gives: bool, error: &str) -> ProtocolError {
    let message = if gives {
        format!("The phone isn't allowed more than before, because that couldn't be saved: {error}")
    } else {
        format!(
            "The phone lost that access only until the cagents service restarts, because the \
             change couldn't be saved. Try again. {error}"
        )
    };
    ProtocolError::new(ProtocolErrorCode::Internal, message, false)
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
    host.phone_access().answer(client, request, |ended| {
        for delivery in host.watchers().deliveries_for(&ended) {
            delivery.abort("what its phone may do changed");
        }
    })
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
            .filter(|(_, bridge)| match &bridge.claim {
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
