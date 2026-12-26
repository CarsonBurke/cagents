//! The person's changes to which phones may act for them here: what the
//! daemon records ([`super::access`]) and the phone's line in
//! `authorized_keys` ([`super::pairing`]), kept in step. Only the desktop,
//! the CLI in the person's own terminal and, over the person's SSH, another
//! of their computers ([`super::introductions`]) make them.
//!
//! The record is the one that allows a phone anything, so it changes first:
//! a line without it lets nobody in, and a phone the daemon no longer allows
//! is cut off even when its line can't be taken out.

use std::path::Path;

use super::{
    access::{Allowed, AllowedPhone, Reply, Request, standing},
    pairing::{AuthorizedKeys, Phone, PublicKey},
};
use crate::{
    control::{ControlClient, ControlError},
    terminal_ipc::ProtocolErrorCode,
};

/// The daemon's record of the phones the person allowed, as a connection to
/// it reads and changes it.
pub trait AccessRecord {
    /// `None` from a daemon older than the record.
    fn phone_access(&mut self, request: Request) -> Result<Option<Reply>, String>;

    /// What it says if it takes no change from here, as from an agent. Any
    /// other failure is not a refusal.
    fn refusal(&mut self) -> Option<String> {
        None
    }
}

impl AccessRecord for ControlClient {
    fn phone_access(&mut self, request: Request) -> Result<Option<Reply>, String> {
        ControlClient::phone_access(self, request).map_err(|error| error.to_string())
    }

    fn refusal(&mut self) -> Option<String> {
        match ControlClient::phone_access(self, Request::List) {
            Err(
                error @ (ControlError::Remote {
                    code: ProtocolErrorCode::PermissionDenied,
                    ..
                }
                | ControlError::ConnectionRejected {
                    code: ProtocolErrorCode::PermissionDenied,
                    ..
                }),
            ) => Some(error.to_string()),
            _ => None,
        }
    }
}

impl<T: AccessRecord> AccessRecord for &mut T {
    fn phone_access(&mut self, request: Request) -> Result<Option<Reply>, String> {
        (**self).phone_access(request)
    }

    fn refusal(&mut self) -> Option<String> {
        (**self).refusal()
    }
}

/// A phone in `authorized_keys`, and what it may do here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paired {
    pub phone: Phone,
    /// `None` for one the person hasn't allowed, which can't connect.
    pub allowed: Option<Allowed>,
}

fn ask(daemon: &mut impl AccessRecord, request: Request) -> Result<Reply, String> {
    daemon.phone_access(request)?.ok_or_else(|| {
        // Phones are this computer's, also in a device's window.
        crate::device_service::local_older_service(
            "The cagents service on this computer is older than this version.",
        )
    })
}

/// The phones the person allowed.
pub fn recorded(daemon: &mut impl AccessRecord) -> Result<Vec<AllowedPhone>, String> {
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
pub fn paired(daemon: &mut impl AccessRecord, phones: Vec<Phone>) -> Result<Vec<Paired>, String> {
    let recorded = recorded(daemon)?;
    Ok(phones
        .into_iter()
        .map(|phone| Paired {
            allowed: standing(&phone, allowed(&recorded, &phone.key.fingerprint())),
            phone,
        })
        .collect())
}

/// Allows the phone with this key fingerprint exactly `allowed`, then pairs
/// it with `line`. If that fails, the phone is allowed what it was before.
pub fn pair<T>(
    daemon: &mut impl AccessRecord,
    phone: &str,
    allowed: &Allowed,
    line: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let before = self::allowed(&recorded(daemon)?, phone);
    allow(daemon, phone, allowed)?;
    line().map_err(|error| {
        let phone = phone.to_owned();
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

/// Allows the phone with this key fingerprint exactly `allowed`.
pub fn allow(daemon: &mut impl AccessRecord, phone: &str, allowed: &Allowed) -> Result<(), String> {
    ask(
        daemon,
        Request::Allow {
            phone: phone.to_owned(),
            allowed: allowed.clone(),
        },
    )
    .map(drop)
}

/// Allows a phone already paired exactly `allowed`, and has its line name it.
/// When the line can't be changed the phone stays allowed, and still does no
/// more than its line says.
pub fn allow_paired(
    daemon: &mut impl AccessRecord,
    keys: &AuthorizedKeys,
    phone: &Phone,
    allowed: &Allowed,
    cli: &Path,
) -> Result<(), String> {
    allow(daemon, &phone.key.fingerprint(), allowed)?;
    keys.renew_phone(&phone.key, cli).map_err(|error| {
        format!(
            "{} is allowed, but its line in {} couldn't be updated, so it can do no more than \
             that line says. {error}",
            phone.name,
            keys.path().display()
        )
    })
}

/// Removes a phone, which ends its connection if it has one. An agent
/// changes nothing.
pub fn remove(
    mut daemon: Result<impl AccessRecord, String>,
    keys: &AuthorizedKeys,
    key: &PublicKey,
) -> Result<(), String> {
    if let Some(refusal) = refusal(&mut daemon) {
        return Err(refusal);
    }
    let removed = unpair(daemon, keys, key);
    forget_pushes(key);
    removed
}

/// Deletes a removed phone's push subscription at once. The daemon stops
/// waking a phone that is no longer paired in any case.
pub fn forget_pushes(key: &PublicKey) {
    if let Some(path) = super::push::enrolments_path() {
        let _ = super::push::forget(&path, &key.fingerprint());
    }
}

fn refusal(daemon: &mut Result<impl AccessRecord, String>) -> Option<String> {
    daemon.as_mut().ok().and_then(AccessRecord::refusal)
}

/// Has the daemon allow a phone nothing and takes out its line, each whether
/// or not the other could be done. An agent does neither.
pub fn unpair(
    mut daemon: Result<impl AccessRecord, String>,
    keys: &AuthorizedKeys,
    key: &PublicKey,
) -> Result<(), String> {
    if let Some(refusal) = refusal(&mut daemon) {
        return Err(refusal);
    }
    let phone = key.fingerprint();
    let disallowed = disallow(daemon, &phone);
    let line = keys.remove_phone(key);
    match (disallowed, line) {
        (Ok(_), Ok(_)) => Ok(()),
        (Ok(Disallowed::Recorded), Err(error)) => Err(format!(
            "The phone can no longer connect, but its key is still in {}: take its line out \
             there. {error}",
            keys.path().display()
        )),
        (Ok(Disallowed::NoRecord), Err(error)) => Err(error),
        (Err(error), Ok(_)) => Err(format!(
            "The phone's key is removed, but cagents may still have it as allowed. To finish, \
             run `cagents mobile remove {phone}`. {error}"
        )),
        (Err(daemon), Err(line)) => Err(format!("The phone isn't fully removed. {line} {daemon}")),
    }
}

/// How the daemon came to allow a phone nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disallowed {
    Recorded,
    /// It is from before there was a record, and goes by the phone's line.
    NoRecord,
}

/// Has the daemon allow the phone with this key fingerprint nothing.
pub fn disallow(
    daemon: Result<impl AccessRecord, String>,
    phone: &str,
) -> Result<Disallowed, String> {
    let request = Request::Remove {
        phone: phone.to_owned(),
    };
    match daemon?.phone_access(request) {
        Ok(Some(_)) => Ok(Disallowed::Recorded),
        Ok(None) => Ok(Disallowed::NoRecord),
        Err(error) => Err(error),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Older than the record of phones.
    struct Older;

    impl AccessRecord for Older {
        fn phone_access(&mut self, _: Request) -> Result<Option<Reply>, String> {
            Ok(None)
        }
    }

    /// It runs in a process of its own: a process selects its device once.
    #[test]
    fn an_older_service_here_is_not_blamed_on_the_device_a_window_shows() {
        const CHILD: &str = "CAGENTS_TEST_PHONES_IN_DEVICE_WINDOW";
        const TEST: &str = "mobile::phones::tests::\
            an_older_service_here_is_not_blamed_on_the_device_a_window_shows";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("HOME", root.path())
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        crate::device::save(crate::device::Device {
            name: "studio".into(),
            host: "studio".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("studio")).unwrap();
        assert_eq!(
            crate::device_service::selected_older_service("It is older."),
            "It is older. Run `cagents device update studio`."
        );
        // A test is a development build, for which no command is known.
        assert_eq!(
            recorded(&mut Older).unwrap_err(),
            "The cagents service on this computer is older than this version."
        );
    }
}
