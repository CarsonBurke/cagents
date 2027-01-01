//! What a client from before a provider existed is sent where a value names
//! that provider.
//!
//! Such a client has no encoding for the provider, so a message holding it is
//! refused or withheld whole. Most messages that name providers are lists and
//! maps, and one chat or account on a new provider would cost that client
//! every other entry. These leave out only the entries it can't read. Mark a
//! field with one of them through `#[serde(serialize_with)]` wherever an entry
//! that is missing is something the client already understands.
//!
//! An entry left out is one the client can't ask a person about. Where its
//! absence could pass for permission to delete something, whoever applies the
//! request asks [`is_known`] first, as the deletion of a channel does.
//!
//! A request is not such a place: leaving out part of what a person asked an
//! older daemon for would do something else than they asked, so it must be
//! refused.

use serde::{Serialize, Serializer};

use super::Provider;
use crate::terminal_ipc::encoding_for;

/// An optional value as absent, where the client can't read it.
pub(crate) fn absent_where_unknown<T, S>(
    value: &Option<T>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    T: Serialize,
    S: Serializer,
{
    let human_readable = serializer.is_human_readable();
    value
        .as_ref()
        .filter(|value| knows_every_provider() || reads(value, human_readable))
        .serialize(serializer)
}

/// A collection [`known_entries`] can leave entries out of.
pub(crate) trait Entries: Serialize {
    type Entry: Serialize;

    fn entries(&self) -> impl Iterator<Item = &Self::Entry>;
}

impl<T: Serialize> Entries for Vec<T> {
    type Entry = T;

    fn entries(&self) -> impl Iterator<Item = &T> {
        self.iter()
    }
}

impl<T: Serialize> Entries for std::collections::BTreeSet<T> {
    type Entry = T;

    fn entries(&self) -> impl Iterator<Item = &T> {
        self.iter()
    }
}

/// A list or set without the entries the client can't read.
pub(crate) fn known_entries<C, S>(entries: &C, serializer: S) -> Result<S::Ok, S::Error>
where
    C: Entries,
    S: Serializer,
{
    if knows_every_provider() {
        return entries.serialize(serializer);
    }
    let human_readable = serializer.is_human_readable();
    // Collected first: the binary layout starts with the count.
    let known: Vec<_> = entries
        .entries()
        .filter(|entry| reads(entry, human_readable))
        .collect();
    known.serialize(serializer)
}

/// A map without the entries whose key or value the client can't read.
pub(crate) fn known_keys<K, V, S>(
    entries: &std::collections::BTreeMap<K, V>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    K: Serialize + Ord,
    V: Serialize,
    S: Serializer,
{
    if knows_every_provider() {
        return entries.serialize(serializer);
    }
    let human_readable = serializer.is_human_readable();
    let known: std::collections::BTreeMap<_, _> = entries
        .iter()
        .filter(|entry| reads(entry, human_readable))
        .collect();
    known.serialize(serializer)
}

/// Drops from `entries` what a client of `protocol` can't read, where the
/// list can't be marked: it is counted before it is encoded, or its
/// declaration is one `scripts/check-protocol-contract` holds to a protocol.
pub fn keep_known<T: Serialize>(protocol: u16, entries: &mut Vec<T>) {
    encoding_for(protocol, || {
        if !knows_every_provider() {
            entries.retain(|entry| reads(entry, false));
        }
    });
}

/// Whether a client of `protocol` can read `value`, whatever it was sent
/// instead of it.
pub fn is_known<T: Serialize>(protocol: u16, value: &T) -> bool {
    encoding_for(protocol, || knows_every_provider() || reads(value, false))
}

/// Whether the client being encoded for, if any, knows every provider there
/// is. Nearly every client does, and is sent its values as they are.
pub(crate) fn knows_every_provider() -> bool {
    Provider::ALL.into_iter().all(Provider::is_encodable)
}

/// Whether `value` has an encoding for the client being encoded for. Encoding
/// it is what finds a provider however deep it lies.
fn reads<T: Serialize>(value: &T, human_readable: bool) -> bool {
    if human_readable {
        serde_json::to_writer(std::io::sink(), value).is_ok()
    } else {
        postcard::to_io(value, std::io::sink()).is_ok()
    }
}
