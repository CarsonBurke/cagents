//! The person's changes to which phones may act for them here: what the
//! daemon records ([`super::access`]) and the phone's line in
//! `authorized_keys` ([`super::pairing`]), kept in step. Only the desktop
//! and the CLI in the person's own terminal make them.
//!
//! The record is the one that allows a phone anything, so it is written
//! before the line that lets the phone in, and a removed phone's line goes
//! first: a change that stops halfway leaves a phone that can do less.

use super::{
    access::{Allowed, AllowedPhone, Reply, Request, standing},
    pairing::{AuthorizedKeys, Phone, PublicKey},
};
use crate::control::ControlClient;

/// A phone in `authorized_keys`, and what it may do here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paired {
    pub phone: Phone,
    /// `None` for one the person hasn't allowed, which can't connect.
    pub allowed: Option<Allowed>,
}

const OLDER_DAEMON: &str = "The cagents service on this computer is older than this version. \
     Restart cagents, then try again.";

fn ask(daemon: &mut ControlClient, request: Request) -> Result<Reply, String> {
    daemon
        .phone_access(request)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| OLDER_DAEMON.into())
}

/// The phones the person allowed.
pub fn recorded(daemon: &mut ControlClient) -> Result<Vec<AllowedPhone>, String> {
    match ask(daemon, Request::List)? {
        Reply::Phones(allowed) => Ok(allowed),
        _ => Err("The cagents service gave an unexpected answer.".into()),
    }
}

fn allowed(recorded: &[AllowedPhone], phone: &str) -> Option<Allowed> {
    recorded
        .iter()
        .find(|recorded| recorded.phone == phone)
        .map(|recorded| recorded.allowed.clone())
}

/// What each of `phones` may do.
pub fn paired(daemon: &mut ControlClient, phones: Vec<Phone>) -> Result<Vec<Paired>, String> {
    let recorded = recorded(daemon)?;
    Ok(phones
        .into_iter()
        .map(|phone| Paired {
            allowed: standing(&phone, allowed(&recorded, &phone.key.fingerprint())),
            phone,
        })
        .collect())
}

/// Allows the phone with this key fingerprint exactly `allowed`, and then
/// writes its line with `line`. If that fails, the phone is allowed what it
/// was before.
pub fn allow<T>(
    daemon: &mut ControlClient,
    phone: &str,
    allowed: &Allowed,
    line: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let before = self::allowed(&recorded(daemon)?, phone);
    let phone = phone.to_owned();
    ask(
        daemon,
        Request::Allow {
            phone: phone.clone(),
            allowed: allowed.clone(),
        },
    )?;
    line().map_err(|error| {
        let undo = match before {
            Some(allowed) => Request::Allow { phone, allowed },
            None => Request::Remove { phone },
        };
        match ask(daemon, undo) {
            Ok(_) => error,
            Err(undo) => format!("{error} It is still allowed here, though: {undo}"),
        }
    })
}

/// Removes a phone, which ends its connection if it has one.
pub fn remove(
    daemon: Result<ControlClient, String>,
    keys: &AuthorizedKeys,
    key: &PublicKey,
) -> Result<(), String> {
    keys.remove_phone(key)?;
    // The daemon stops waking a phone that is no longer paired in any case;
    // this also deletes its push subscription at once.
    if let Some(path) = super::push::enrolments_path() {
        let _ = super::push::forget(&path, &key.fingerprint());
    }
    let phone = key.fingerprint();
    disallow(daemon, &phone).map_err(|error| {
        format!(
            "The phone's key is removed, but cagents still has it as allowed. To finish, run \
             `cagents mobile remove {phone}`. {error}"
        )
    })
}

/// Has the daemon allow the phone with this key fingerprint nothing.
pub fn disallow(daemon: Result<ControlClient, String>, phone: &str) -> Result<(), String> {
    let request = Request::Remove {
        phone: phone.to_owned(),
    };
    // An older daemon kept no record to remove it from.
    daemon?
        .phone_access(request)
        .map(drop)
        .map_err(|error| error.to_string())
}

/// The phone among `phones` that the person means by its name or its key's
/// fingerprint.
pub fn find<'a>(
    phones: impl Iterator<Item = &'a Phone> + Clone,
    wanted: &str,
) -> Result<&'a Phone, &'static str> {
    if let Some(exact) = phones
        .clone()
        .find(|phone| phone.key.fingerprint() == wanted)
    {
        return Ok(exact);
    }
    let mut named = phones.filter(|phone| phone.name == wanted);
    let found = named
        .next()
        .ok_or("No paired phone matches that name or fingerprint")?;
    if named.any(|phone| phone.key != found.key) {
        return Err("More than one phone has that name. Use its SSH fingerprint.");
    }
    Ok(found)
}
