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
    /// Where a phone removed here may still be let in.
    pub left: Vec<Left>,
    /// Why some of this couldn't be read, if it couldn't.
    pub unreadable: Option<String>,
}

impl Devices {
    pub(super) fn read() -> Self {
        let introductions = introductions::path().map(|path| Introductions::load(&path));
        // Without them nothing can be offered: it would be refused.
        let introductions = match introductions.unwrap_or_else(|| Ok(Introductions::default())) {
            Ok(introductions) => introductions,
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

/// Has the devices that may still let in a phone removed here remove it.
pub(super) fn withdraw() -> Withdrawal {
    let Some(path) = introductions::path() else {
        return Withdrawal::default();
    };
    let known = cagents::device::known().unwrap_or_default();
    introductions::withdraw_left(&path, None, &known, &cagents::device::run_cli).unwrap_or_else(
        |error| {
            tracing::warn!("{error}");
            Withdrawal::default()
        },
    )
}

/// Stops asking a device to remove a phone.
pub(super) fn forget(left: &Left) -> Result<(), String> {
    introductions::path().map_or(Ok(()), |path| introductions::forget(&path, left))
}
