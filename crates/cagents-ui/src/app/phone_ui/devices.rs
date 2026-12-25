//! The person's saved devices, as places a paired phone can be let in too.
//! See `cagents::mobile::introductions`.

use cagents::{
    device::{Device, DeviceId},
    mobile::{
        introductions::{self, Here, Introductions, Left, Offer, Withdrawal},
        pairing::{AuthorizedKeys, PublicKey},
        reach,
    },
};

use super::host;

/// What the popover offers and shows of devices.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Devices {
    pub known: Vec<(DeviceId, Device)>,
    pub introductions: Introductions,
    /// Those that haven't confirmed what the person last chose for a phone.
    pub left: Vec<Left>,
    /// Why some of this couldn't be read, if it couldn't.
    pub unreadable: Option<String>,
}

impl Devices {
    pub(super) fn read() -> Self {
        let introductions = introductions::path().map(|path| Introductions::load(&path));
        // Without them nothing can be offered: it would be refused.
        let introductions = match introductions.unwrap_or_else(|| Ok(Introductions::default())) {
            Ok(introductions) => caught_up(introductions),
            Err(error) => {
                return Self {
                    unreadable: Some(error),
                    ..Self::default()
                };
            }
        };
        let (known, unreadable) = match cagents::device::known() {
            Ok(known) => (known, None),
            Err(error) => (
                Vec::new(),
                Some(format!("Couldn't read your saved devices: {error}")),
            ),
        };
        Self {
            left: introductions.left(),
            introductions,
            known,
            unreadable,
        }
    }

    /// Those that the phone with this key can be let in on.
    pub fn offers(&self, key: &PublicKey) -> Vec<Offer> {
        self.introductions.offers(key, &self.known)
    }

    /// All of them, for the question of whether to pair the phone with this
    /// key. `None` while they, or where it is let in, can't be read.
    pub fn choices(&self, key: &PublicKey) -> Option<Vec<Offer>> {
        self.unreadable
            .is_none()
            .then(|| self.introductions.choices(key, &self.known))
    }
}

/// See [`Introductions::caught_up`].
fn caught_up(introductions: Introductions) -> Introductions {
    match AuthorizedKeys::of_user() {
        Ok(keys) => introductions.caught_up(host::daemon, &keys),
        Err(_) => introductions,
    }
}

/// A phone being let in on the devices the person ticked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reaching {
    /// The phone's key fingerprint.
    pub phone: String,
    pub name: String,
    pub devices: Vec<Offer>,
}

impl Reaching {
    pub fn names(&self) -> String {
        names(self.devices.iter().map(|offer| offer.device.name.as_str()))
    }
}

/// "laptop, desk and home-server".
pub fn names<'a>(names: impl Iterator<Item = &'a str>) -> String {
    let mut names: Vec<_> = names.collect();
    let last = names.pop().unwrap_or_default();
    if names.is_empty() {
        return last.to_owned();
    }
    format!("{} and {last}", names.join(", "))
}

/// Has the devices let the phone in. Returns what to say of those that
/// didn't.
pub(super) fn introduce(reaching: &Reaching) -> Vec<String> {
    let introduce = || -> Result<Vec<String>, String> {
        let path = introductions::path().ok_or("There is no data directory.")?;
        let keys = AuthorizedKeys::of_user().map_err(|error| error.to_string())?;
        let known = cagents::device::known().map_err(|error| error.to_string())?;
        let host_key = reach::own_host_key();
        let here = Here {
            path: &path,
            keys: &keys,
            known: &known,
            host_key: host_key.as_deref(),
        };
        Ok(introductions::introduce_all(
            here,
            host::daemon,
            &reaching.phone,
            &reaching.devices,
            &cagents::device::run_cli,
        ))
    };
    introduce().unwrap_or_else(|error| vec![error])
}

/// Has the devices that haven't confirmed what the person last chose for a
/// phone do it.
pub(super) fn withdraw() -> Withdrawal {
    let Some(path) = introductions::path() else {
        return Withdrawal::default();
    };
    // Usually none is left to ask, which spares the rest.
    if Introductions::load(&path).is_ok_and(|kept| caught_up(kept).left().is_empty()) {
        return Withdrawal::default();
    }
    let run = &cagents::device::run_cli;
    let asked = match (AuthorizedKeys::of_user(), cagents::device::known()) {
        (Ok(keys), Ok(known)) => {
            let host_key = reach::own_host_key();
            let here = Here {
                path: &path,
                keys: &keys,
                known: &known,
                host_key: host_key.as_deref(),
            };
            introductions::ask_left(here, host::daemon, run)
        }
        // Allowing a phone less needs both; removing one doesn't.
        (_, known) => introductions::withdraw_left(&path, None, &known.unwrap_or_default(), run),
    };
    asked.unwrap_or_else(|error| {
        tracing::warn!("{error}");
        Withdrawal::default()
    })
}

/// Stops asking a device about a phone.
pub(super) fn forget(left: &Left) -> Result<(), String> {
    introductions::path().map_or(Ok(()), |path| introductions::forget(&path, left))
}
