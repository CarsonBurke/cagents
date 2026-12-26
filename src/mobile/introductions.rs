//! Letting a phone paired with this computer reach the person's saved devices
//! too, without pairing with each.
//!
//! This computer asks a device over the person's own SSH, as it reaches the
//! device for anything else, to let the phone in ([`introduce`]). The device
//! records the phone and authorizes its key as pairing there would
//! ([`receive`]), and answers how a phone reaches it. The phone's bridge here
//! then tells the phone ([`Computers`]).
//!
//! What is kept, privately beside the daemon's record of allowed phones, only
//! ever says what to offer, to tell a phone and to undo. It allows nobody
//! anything, so losing it loses offers. A file that can't be read is left as
//! it is and refuses every change.
//!
//! What takes something from a phone is done whenever it arrives, and is asked
//! for again until it is. Letting one in or allowing it more is only ever
//! asked by the person, for what the phone may do on the device as they saw it:
//! the device names each such state by a token ([`Present`]), and refuses a
//! request made for another.
//!
//! A phone let in this way is known only to the devices the person ticked:
//! none of them lets it in elsewhere, nor tells it of other computers.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::IpAddr,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    thread,
    time::{Duration, SystemTime},
};

use cagents_mobile_api::IntroducedComputer;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;

use super::{
    access::{Allowed, Claim, is_fingerprint, standing},
    pairing::{self, AuthorizedKeys, PublicKey},
    phones::{self, AccessRecord},
    push,
    reach::Network,
};
use crate::{
    device::{Device, DeviceId},
    process::ProcessOutput,
};

const VERSION: u32 = 1;
/// The version of a request that goes by tokens. A cagents from before them
/// refuses it as [`OLDER`] says, and does nothing: it would let in whatever
/// asks again.
const TOKENS: u32 = 2;
const OLDER: &str = "Its cagents is older than the request. Update it.";
/// The longest request a device reads.
pub const MAX_REQUEST: usize = 16 * 1024;
/// The most computers a phone is told of, and addresses of each: a phone
/// takes no more.
const MAX_COMPUTERS: usize = 32;
const MAX_HOSTS: usize = 16;
const MAX_USER: usize = 64;
/// How much of a device's own words about a failure is shown.
const MAX_REASON: usize = 200;

/// How long a device from before tokens whose answer was lost may still be
/// letting the phone in, and how long one is asked for the same choice by the
/// person: longer than it is waited for.
const LATE: Duration = Duration::from_secs(120);

const INTRODUCE: &str = "--json mobile introduce";
const WITHDRAW: &str = "--json mobile withdraw";

// ---------------------------------------------------------------------------
// What the two computers say to each other
// ---------------------------------------------------------------------------

/// Asks a device to let a phone in, and to allow it no more than this.
#[derive(Serialize, Deserialize)]
struct IntroduceRequest {
    version: u32,
    /// The device meant, which another computer now reached as it isn't.
    device: DeviceId,
    key: String,
    name: String,
    allowed: Allowed,
    /// The state the person asks this for, as the device named it. `None` for
    /// a phone the device was never heard to know, which it answers with
    /// [`Received::first`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<Uuid>,
    /// Asked by cagents itself, which lets nothing in and allows no more.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    repeat: bool,
}

/// Asks a device to let a phone in no longer.
#[derive(Serialize, Deserialize)]
struct WithdrawRequest {
    version: u32,
    device: DeviceId,
    key: String,
}

/// How a phone reaches a device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reach {
    pub user: String,
    pub port: u16,
    /// The fingerprint of its Ed25519 host key.
    pub host_key: String,
    pub hosts: Vec<String>,
}

impl Reach {
    /// This without the addresses a phone can't use, or why no phone could
    /// be told of it.
    fn usable(mut self) -> Result<Self, &'static str> {
        if self.port == 0 {
            return Err("It gave no SSH port.");
        }
        if !is_user(&self.user) {
            return Err("Its user name can't be used here.");
        }
        if !is_fingerprint(&self.host_key) {
            return Err("It gave no Ed25519 SSH host key.");
        }
        let mut seen = BTreeSet::new();
        self.hosts
            .retain(|host| is_host(host) && seen.insert(host.clone()));
        self.hosts.truncate(MAX_HOSTS);
        if self.hosts.is_empty() {
            return Err("It has no address a phone can use.");
        }
        Ok(self)
    }

    /// What this computer answers.
    fn of(network: Network) -> Result<Self, String> {
        if !network.listening {
            return Err("No SSH server is running there.".into());
        }
        let hosts = network.hosts();
        Self {
            user: network.user,
            port: network.port,
            host_key: network
                .host_key
                .ok_or("Its SSH server has no Ed25519 host key.")?,
            hosts,
        }
        .usable()
        .map_err(Into::into)
    }
}

/// What a phone may do on a device, until something is asked or done there
/// about it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Present {
    pub token: Uuid,
    /// `None` for a phone that isn't allowed there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed: Option<Allowed>,
}

/// A device's answer to being asked to let a phone in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Received {
    #[serde(flatten)]
    pub reach: Reach,
    /// Whether the phone was already paired there on its own.
    pub known: bool,
    /// Whether the phone may do less there than asked, because the request
    /// wasn't for its present state.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refused: bool,
    /// Whether `present` is the first this device names for the phone, or for
    /// one it lost its notes of. It lets the phone in once asked with that, so
    /// that a first request that arrives late, after the phone was removed,
    /// doesn't.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub first: bool,
    /// `None` from and to a cagents from before tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub present: Option<Present>,
}

/// A device's answer to being asked to let a phone in no longer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Withdrawn {
    /// False for a phone that wasn't introduced there: it keeps what it has.
    pub removed: bool,
    /// Whether the phone is allowed there still, having been paired there on
    /// its own.
    pub allowed: bool,
    /// As in [`Present`]. `None` from a cagents from before tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<Uuid>,
}

/// Whether a phone can use `host`: a DNS name, or an address that means the
/// same computer from another one. An address with a zone doesn't.
fn is_host(host: &str) -> bool {
    if let Ok(address) = host.parse::<IpAddr>() {
        return match address.to_canonical() {
            IpAddr::V4(address) => {
                !(address.is_loopback()
                    || address.is_unspecified()
                    || address.is_link_local()
                    || address.is_multicast()
                    || address.is_broadcast())
            }
            IpAddr::V6(address) => {
                !(address.is_loopback()
                    || address.is_unspecified()
                    || address.is_unicast_link_local()
                    || address.is_multicast())
            }
        };
    }
    let label = |label: &str| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    };
    let last = host.rsplit('.').next().unwrap_or_default();
    host.len() <= 253
        && host.split('.').all(label)
        // Resolvers read a name that ends in a number as an address.
        && !last.bytes().all(|byte| byte.is_ascii_digit())
        && !last.to_ascii_lowercase().starts_with("0x")
        && !last.eq_ignore_ascii_case("localhost")
}

fn is_user(user: &str) -> bool {
    (1..=MAX_USER).contains(&user.len())
        && !user.starts_with('-')
        && user
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-@+".contains(&byte))
}

// ---------------------------------------------------------------------------
// The file
// ---------------------------------------------------------------------------

/// What this computer keeps of phones introduced to it, and by it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Introductions {
    /// Phones another computer introduced here, by key fingerprint. Pairing
    /// one here, or allowing it here by hand, takes it out.
    received: BTreeSet<String>,
    /// What each phone that was asked about or removed here may do here, by
    /// key fingerprint. Kept once the phone is gone, to refuse what was asked
    /// before.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    present: BTreeMap<String, Present>,
    /// Phones this computer introduced, by key fingerprint.
    given: BTreeMap<String, Given>,
    /// The tokens for phones that devices removed when asked from here, for
    /// the person to let them in again.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    removed: BTreeMap<String, BTreeMap<DeviceId, Uuid>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Given {
    name: String,
    key: String,
    devices: BTreeMap<DeviceId, Introduction>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Introduction {
    /// The device as it was asked, to undo this once it is no longer saved.
    device: Device,
    state: State,
    /// When it was asked to let the phone in, in milliseconds since the Unix
    /// epoch, until it answers that it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asked: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    /// The device was asked and may have let the phone in.
    Asked,
    Introduced(Reach),
    /// The person removed the phone; the device hasn't said it did too.
    Withdrawing,
    /// The person let the phone in once more, and the device hasn't said that
    /// it may do just that there. It is asked to allow no more than that until
    /// it does, and the person to allow the rest.
    Waiting,
}

/// Where this is kept.
pub fn path() -> Option<PathBuf> {
    crate::instance::project_dirs()
        .map(|directories| directories.data_dir().join("phone-introductions.json"))
}

impl Introductions {
    pub fn load(path: &Path) -> Result<Self, String> {
        fn unreadable(path: &Path, error: impl std::fmt::Display) -> String {
            format!(
                "Couldn't read which devices phones were let in on, in {}: {error}",
                path.display()
            )
        }
        match push::read_private(path).map_err(|error| unreadable(path, error))? {
            Some(contents) => {
                serde_json::from_slice(&contents).map_err(|error| unreadable(path, error))
            }
            None => Ok(Self::default()),
        }
    }

    /// Changes the file under its lock, unless `change` fails.
    fn update<T>(
        path: &Path,
        change: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        let unsaved = |error: io::Error| {
            format!("Couldn't save which devices phones were let in on: {error}")
        };
        let _lock = lock(path, "lock")?;
        let previous = Self::load(path)?;
        let mut next = previous.clone();
        let result = change(&mut next)?;
        next.given.retain(|_, given| !given.devices.is_empty());
        if next != previous {
            let contents = serde_json::to_vec(&next).map_err(|error| unsaved(error.into()))?;
            // A larger file couldn't be read again.
            if contents.len() as u64 > push::MAX_FILE {
                return Err(unsaved(io::Error::other("there are too many")));
            }
            push::write_private(path, &contents).map_err(unsaved)?;
        }
        Ok(result)
    }

    /// Names what `phone` may do here from now on, so that nothing asked for
    /// what it could before lets it do more. Without `remember`, only for one
    /// that was named already.
    fn note(&mut self, phone: &str, allowed: Option<Allowed>, remember: bool) -> Option<Present> {
        if !remember && !self.present.contains_key(phone) {
            return None;
        }
        let present = Present {
            token: Uuid::new_v4(),
            allowed,
        };
        self.present.insert(phone.to_owned(), present.clone());
        Some(present)
    }

    /// Whether `token` is for what `phone` may do here now. The daemon's record
    /// may have changed without this file, as by an older cagents.
    fn is_present(&self, phone: &str, token: Option<Uuid>, recorded: Option<&Allowed>) -> bool {
        self.present.get(phone).is_some_and(|present| {
            token == Some(present.token) && present.allowed.as_ref() == recorded
        })
    }

    /// This, with a phone that is set up here no more to be removed from its
    /// devices too: removing it wasn't noted if this couldn't be saved, or an
    /// older cagents did it. `daemon` is this computer's.
    #[must_use]
    pub fn caught_up<D: AccessRecord>(
        mut self,
        daemon: impl FnOnce() -> Result<D, String>,
        keys: &AuthorizedKeys,
    ) -> Self {
        let settled = |given: &Given| {
            let mut devices = given.devices.values();
            devices.all(|to| to.state == State::Withdrawing)
        };
        if self.given.values().all(settled) {
            return self;
        }
        // Whatever can't be read says nothing of a phone being gone.
        let (Ok(recorded), Ok(lines)) = (
            daemon().and_then(|mut daemon| phones::recorded(&mut daemon)),
            keys.phones(),
        ) else {
            return self;
        };
        for (phone, given) in &mut self.given {
            if recorded.iter().any(|recorded| recorded.phone == *phone)
                || lines.iter().any(|line| line.key.fingerprint() == *phone)
            {
                continue;
            }
            for to in given.devices.values_mut() {
                to.state = State::Withdrawing;
            }
        }
        self
    }

    /// The names of the devices `phone` was let in on from here, or may have
    /// been, except those that [`Self::left`] names.
    pub fn devices(&self, phone: &str) -> Vec<&str> {
        self.given
            .get(phone)
            .into_iter()
            .flat_map(|given| given.devices.values())
            .filter(|to| !matches!(to.state, State::Withdrawing | State::Waiting))
            .map(|to| to.device.name.as_str())
            .collect()
    }

    /// The devices `phone` was let in on from here, or may have been, and that
    /// aren't to remove it, with their names.
    fn letting_in(&self, phone: &str) -> Vec<(DeviceId, String)> {
        let devices = self.given.get(phone).into_iter();
        devices
            .flat_map(|given| &given.devices)
            .filter(|(_, to)| to.state != State::Withdrawing)
            .map(|(id, to)| (*id, to.device.name.clone()))
            .collect()
    }

    /// Whether `device` lets `phone` in, as far as is known. `None` for one it
    /// wasn't let in on from here, or that has removed it since.
    pub fn lets_in(&self, phone: &str, device: DeviceId) -> Option<LetsIn> {
        let to = self.given.get(phone)?.devices.get(&device)?;
        Some(match to.state {
            State::Introduced(_) => LetsIn::Yes,
            State::Asked | State::Withdrawing | State::Waiting => LetsIn::Perhaps,
        })
    }

    /// Whether `device` lets `phone` in, or may, and isn't to remove it.
    pub fn keeps(&self, phone: &str, device: DeviceId) -> bool {
        self.given
            .get(phone)
            .and_then(|given| given.devices.get(&device))
            .is_some_and(|to| to.state != State::Withdrawing)
    }

    /// Whether any device lets `phone` in from here, or may.
    pub fn knows(&self, phone: &str) -> bool {
        self.given.contains_key(phone)
    }

    fn introduction(&mut self, phone: &str, device: DeviceId) -> Option<&mut Introduction> {
        self.given.get_mut(phone)?.devices.get_mut(&device)
    }

    fn forget(&mut self, phone: &str, device: DeviceId) {
        if let Some(given) = self.given.get_mut(phone) {
            given.devices.remove(&device);
        }
    }

    fn forget_withdrawing(&mut self, left: &Left) {
        if self
            .introduction(&left.phone, left.id)
            .is_some_and(|to| to.state == State::Withdrawing)
        {
            self.forget(&left.phone, left.id);
        }
    }

    /// The devices among `known` that the phone with this key can be let in
    /// on: not those that did, nor those [`Self::left`] names for it. None for
    /// one that another computer introduced here.
    pub fn offers(&self, key: &PublicKey, known: &[(DeviceId, Device)]) -> Vec<Offer> {
        let phone = key.fingerprint();
        if !key.is_ed25519() || self.received.contains(&phone) {
            return Vec::new();
        }
        let given = self.given.get(&phone);
        known
            .iter()
            .filter(|(id, _)| {
                !given.is_some_and(|given| {
                    given
                        .devices
                        .get(id)
                        .is_some_and(|to| matches!(to.state, State::Introduced(_) | State::Waiting))
                })
            })
            .map(|(id, device)| self.offer(&phone, *id, device))
            .collect()
    }

    /// All of `known`, for the person who pairs the phone with this key here:
    /// those that let it in already too, since pairing it again takes it from
    /// the ones not chosen. See [`on_its_own`].
    pub fn choices(&self, key: &PublicKey, known: &[(DeviceId, Device)]) -> Vec<Offer> {
        if !key.is_ed25519() {
            return Vec::new();
        }
        let phone = key.fingerprint();
        known
            .iter()
            .map(|(id, device)| self.offer(&phone, *id, device))
            .collect()
    }

    fn offer(&self, phone: &str, id: DeviceId, device: &Device) -> Offer {
        let removed = self.removed.get(phone);
        Offer {
            id,
            device: device.clone(),
            token: removed.and_then(|devices| devices.get(&id)).copied(),
        }
    }

    /// The devices that haven't said they do what the person last chose for a
    /// phone.
    pub fn left(&self) -> Vec<Left> {
        self.given
            .iter()
            .flat_map(|(phone, given)| {
                given.devices.iter().filter_map(|(id, to)| {
                    let what = match to.state {
                        State::Withdrawing => Unsettled::Removal,
                        State::Waiting => Unsettled::AllowedAgain,
                        State::Asked | State::Introduced(_) => return None,
                    };
                    Some(Left {
                        phone: phone.clone(),
                        phone_name: given.name.clone(),
                        id: *id,
                        device: to.device.name.clone(),
                        what,
                    })
                })
            })
            .collect()
    }

    /// The computers `phone` was let in on, by the names they are saved
    /// under now.
    fn computers(&self, phone: &str, known: &[(DeviceId, Device)]) -> Vec<IntroducedComputer> {
        if self.received.contains(phone) {
            return Vec::new();
        }
        let Some(given) = self.given.get(phone) else {
            return Vec::new();
        };
        known
            .iter()
            .filter_map(|(id, device)| match &given.devices.get(id)?.state {
                State::Introduced(reach) => {
                    let reach = reach.clone().usable().ok()?;
                    Some(IntroducedComputer {
                        name: device.name.clone(),
                        user: reach.user,
                        port: reach.port,
                        host_key: reach.host_key,
                        hosts: reach.hosts,
                    })
                }
                State::Asked | State::Withdrawing | State::Waiting => None,
            })
            .take(MAX_COMPUTERS)
            .collect()
    }
}

/// The lock `name` beside the file at `path`, held until it is dropped.
fn lock(path: &Path, name: &str) -> Result<crate::instance::OwnedLock, String> {
    let directory = path.parent().unwrap_or(Path::new("."));
    crate::secure_file::prepare_private_directory(directory)
        .and_then(|()| crate::instance::owned_lock(&path.with_extension(name), libc::LOCK_EX))
        .map_err(|error| format!("Couldn't open {}: {error}", directory.display()))
}

/// Held while a phone is let in on this computer or removed from it, so that
/// what the file says of it and what it may do change together.
fn changing_phones(path: &Path) -> Result<crate::instance::OwnedLock, String> {
    lock(path, "phones.lock")
}

/// Held while `device` is asked something, so that what it was asked last is
/// also what it did last.
fn asking(path: &Path, device: DeviceId) -> Result<crate::instance::OwnedLock, String> {
    lock(path, &format!("{device}.lock"))
}

// ---------------------------------------------------------------------------
// On the device
// ---------------------------------------------------------------------------

/// Reads a request, after checking that it is for this computer, which is
/// `own`, and that its phone's key is one Ed25519 key.
fn request<T: DeserializeOwned>(
    own: Option<DeviceId>,
    input: &[u8],
    parts: impl FnOnce(&T) -> (u32, DeviceId, &str),
) -> Result<(T, PublicKey), String> {
    const UNREADABLE: &str = "It couldn't read the request.";
    if input.len() > MAX_REQUEST {
        return Err(UNREADABLE.into());
    }
    let request: T = serde_json::from_slice(input).map_err(|_| UNREADABLE)?;
    let (version, device, text) = parts(&request);
    if !(VERSION..=TOKENS).contains(&version) {
        return Err(OLDER.into());
    }
    if own != Some(device) {
        return Err("This isn't the computer that was saved. Connect to it again first.".into());
    }
    let key = PublicKey::parse(text)
        .filter(|key| key.is_ed25519() && key.openssh() == text)
        .ok_or("The phone's key isn't an Ed25519 key.")?;
    Ok((request, key))
}

/// Lets in a phone that another of the person's computers introduces, as
/// `input` asks. It can be asked again after being cut off anywhere.
///
/// A phone introduced before may do no more than this request allows from now
/// on. It is let in, or may do more than before, only if the request is for
/// what it may do here at present: see [`Present`]. One paired or allowed here
/// on its own keeps exactly what it has, and [`give_up`] leaves it.
pub fn receive(
    path: &Path,
    mut daemon: impl AccessRecord,
    own: Option<DeviceId>,
    keys: &AuthorizedKeys,
    cli: &Path,
    input: &[u8],
    network: impl FnOnce() -> Network,
) -> Result<Received, String> {
    let (request, key) = request(own, input, |request: &IntroduceRequest| {
        (request.version, request.device, request.key.as_str())
    })?;
    if !request.allowed.is_well_formed() {
        return Err("It couldn't read the request.".into());
    }
    // The daemon refuses an agent here, before anything is written.
    phones::recorded(&mut daemon)?;
    // Before looking at the network, which takes a while: being asked to give
    // the phone up meanwhile waits for this.
    let _changing = changing_phones(path)?;
    let phone = key.fingerprint();
    let introductions = Introductions::load(path)?;
    let introduced = introductions.received.contains(&phone);
    let mut recorded = phones::recorded(&mut daemon)?
        .into_iter()
        .find(|recorded| recorded.phone == phone)
        .map(|recorded| recorded.allowed);
    let known = recorded.is_some() && !introduced;
    let tokens = request.version >= TOKENS;
    let unnamed = !introductions.present.contains_key(&phone);
    // A cagents from before tokens can't ask again with one.
    let for_present = !request.repeat
        && (introductions.is_present(&phone, request.token, recorded.as_ref())
            || unnamed && !tokens);
    let asked = request.allowed.both(&Allowed::asked());
    // What this takes away is taken whatever state it was asked for, and
    // before anything else can fail.
    if introduced && let Some(before) = &recorded {
        let less = before.both(&asked);
        if less != *before {
            phones::allow(&mut daemon, &phone, &less)?;
            recorded = Some(less);
        }
    }
    let reach = Reach::of(network())?;
    if !for_present {
        let refused = !known && recorded.as_ref().is_none_or(|now| !now.includes(&asked));
        let present = Introductions::update(path, |introductions| {
            Ok(introductions.note(&phone, recorded, tokens))
        })?;
        if refused && !tokens {
            return Err(
                "Update cagents on the computer that asked it to let the phone in first.".into(),
            );
        }
        return Ok(Received {
            reach,
            known,
            refused,
            first: unnamed,
            present,
        });
    }
    let command = pairing::bridge_command(cli, &key)?;
    let name = pairing::device_name(&request.name);
    let paired = keys
        .phones()
        .map_err(|error| format!("Couldn't read {}: {error}", keys.path().display()))?
        .into_iter()
        .find(|line| line.key == key && standing(line, recorded.clone()).is_some());
    let allowed = match &recorded {
        Some(recorded) if known => recorded.clone(),
        _ => asked,
    };
    let record = &mut daemon;
    let present = Introductions::update(path, |introductions| {
        // A removal here that wasn't noted shows no more once it is let in.
        *introductions = std::mem::take(introductions).caught_up(move || Ok(record), keys);
        if !known {
            introductions.received.insert(phone.clone());
        }
        Ok(introductions.note(&phone, Some(allowed.clone()), tokens))
    })?;
    match paired {
        Some(_) if known => {}
        // Introduced again, it may do what the person allows it this time.
        Some(line) => {
            if recorded.as_ref() != Some(&allowed)
                || standing(&line, recorded.clone()).as_ref() != Some(&allowed)
            {
                phones::allow_paired(&mut daemon, keys, &line, &allowed, cli)?;
            }
        }
        // The person may have allowed it here, with only its line missing.
        None => {
            phones::pair(&mut daemon, &phone, &allowed, || {
                keys.add_phone(&key, &name, &command)
            })?;
        }
    }
    Ok(Received {
        reach,
        known,
        refused: false,
        first: false,
        present,
    })
}

/// Removes the phone `input` names, if it was introduced here, whatever was
/// asked for it before. Also returns that phone.
pub fn give_up(
    path: &Path,
    mut daemon: impl AccessRecord,
    own: Option<DeviceId>,
    keys: &AuthorizedKeys,
    input: &[u8],
) -> Result<(PublicKey, Withdrawn), String> {
    let (_, key) = request(own, input, |request: &WithdrawRequest| {
        (request.version, request.device, request.key.as_str())
    })?;
    phones::recorded(&mut daemon)?;
    let phone = key.fingerprint();
    let _changing = changing_phones(path)?;
    let removed = Introductions::load(path)?.received.contains(&phone);
    let kept = if removed {
        None
    } else {
        phones::recorded(&mut daemon)?
            .into_iter()
            .find(|recorded| recorded.phone == phone)
            .map(|recorded| recorded.allowed)
    };
    let allowed = kept.is_some();
    if removed {
        phones::unpair(Ok(daemon), keys, &key)?;
    }
    // Also for a phone not known here: a request to let it in may be on its
    // way still.
    let present = Introductions::update(path, |introductions| {
        introductions.received.remove(&phone);
        Ok(introductions.note(&phone, kept, true))
    })?;
    let withdrawn = Withdrawn {
        removed,
        allowed,
        token: present.map(|present| present.token),
    };
    Ok((key, withdrawn))
}

/// Does `work`, which pairs or allows this phone here for the person. It is
/// then paired here on its own, whoever introduced it before.
///
/// `chosen` are the devices the person chose for a phone they pair. Any other
/// that lets it in, or may, is to remove it. So is every one if the phone was
/// removed here without that being noted: see [`Introductions::caught_up`].
/// This is noted first, as nothing would tell afterwards, and nothing is done
/// if it can't be.
pub fn on_its_own<D: AccessRecord, T>(
    path: Option<&Path>,
    mut daemon: D,
    keys: &AuthorizedKeys,
    phone: &str,
    chosen: Option<&[DeviceId]>,
    work: impl FnOnce(D) -> Result<T, String>,
) -> Result<T, String> {
    let Some(path) = path else {
        return work(daemon);
    };
    let _changing = changing_phones(path).ok();
    let kept = match Introductions::load(path) {
        Ok(kept) => kept,
        Err(error) if chosen.is_some() => {
            return Err(format!(
                "The phone wasn't paired, as it may be allowed on devices you didn't choose. \
                 {error}"
            ));
        }
        // Allowing it may be to allow it less, which waits on nothing.
        Err(_) => Introductions::default(),
    };
    let mut removing = kept.letting_in(phone);
    let record = &mut daemon;
    let gone = !removing.is_empty()
        && kept
            .caught_up(move || Ok(record), keys)
            .letting_in(phone)
            .is_empty();
    removing.retain(|(id, _)| gone || chosen.is_some_and(|chosen| !chosen.contains(id)));
    let mut before = Vec::new();
    if !removing.is_empty() {
        // The daemon refuses an agent here, before anything is written.
        phones::recorded(&mut daemon)?;
        before = Introductions::update(path, |introductions| {
            let states = removing.iter().filter_map(|(id, _)| {
                let to = introductions.introduction(phone, *id)?;
                Some((*id, std::mem::replace(&mut to.state, State::Withdrawing)))
            });
            Ok(states.collect())
        })
        .map_err(|error| {
            let names: Vec<_> = removing.iter().map(|(_, name)| name.as_str()).collect();
            format!(
                "Nothing was changed. The phone may still be allowed on {}, and that it is to be \
                 removed there couldn't be noted. {error}",
                names.join(", ")
            )
        })?;
    }
    let done = work(daemon);
    let noted = Introductions::update(path, |introductions| {
        if done.is_err() {
            // It is allowed here as before, and there too. One that was gone
            // stays to be removed.
            for (id, state) in before.into_iter().filter(|_| !gone) {
                if let Some(to) = introductions.introduction(phone, id)
                    && to.state == State::Withdrawing
                {
                    to.state = state;
                }
            }
            return Ok(());
        }
        introductions.received.remove(phone);
        // Chosen again, it is no longer to be removed there.
        for id in chosen.unwrap_or_default() {
            if let Some(to) = introductions.introduction(phone, *id)
                && to.state == State::Withdrawing
            {
                to.state = State::Waiting;
            }
        }
        Ok(())
    });
    if let Err(error) = noted {
        tracing::warn!("{error}");
    }
    done
}

// ---------------------------------------------------------------------------
// On the computer the phone paired with
// ---------------------------------------------------------------------------

/// A device a phone can be let in on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub id: DeviceId,
    pub device: Device,
    /// The state of the phone there that the person is shown, or `None` if the
    /// device hasn't said.
    pub token: Option<Uuid>,
}

/// Whether a device lets in a phone it was asked to from here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LetsIn {
    /// It said it does, and nothing was asked of it since.
    Yes,
    /// It hasn't answered what it was asked last.
    Perhaps,
}

/// A device that hasn't said it does what the person last chose for a phone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Left {
    /// The phone's key fingerprint.
    pub phone: String,
    pub phone_name: String,
    pub id: DeviceId,
    /// The device's name.
    pub device: String,
    pub what: Unsettled,
}

/// What a device named in [`Left`] hasn't done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unsettled {
    /// It is to remove the phone.
    Removal,
    /// It is to allow the phone what it may do here now. cagents itself only
    /// asks it to allow no more than that.
    AllowedAgain,
}

impl Left {
    /// What to say of a device that has the phone paired with itself.
    pub fn paired_separately(&self) -> String {
        format!(
            "{} is still allowed on {}, where it was paired separately. Remove it there.",
            self.phone_name, self.device
        )
    }
}

/// What came of asking the devices [`Introductions::left`] names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Withdrawal {
    /// Those that haven't, and what to say of each.
    pub left: Vec<(Left, String)>,
    /// Those the phone was paired with separately, which keep it and aren't
    /// asked again.
    pub separate: Vec<Left>,
    /// Those that answered that the phone may do less there than the person
    /// chose, who is to allow it there again.
    pub less: Vec<(Left, Present)>,
}

/// Runs `cagents ARGUMENTS` on a device; see [`crate::device::run_cli`].
pub trait Run: Fn(&Device, &'static str, Vec<u8>) -> io::Result<ProcessOutput> + Sync {}
impl<F: Fn(&Device, &'static str, Vec<u8>) -> io::Result<ProcessOutput> + Sync> Run for F {}

/// Why a device did not do what it was asked.
#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    /// It wasn't reached or has no cagents that could, so it did nothing.
    Unable(String),
    /// It may have.
    Failed(String),
}

impl Refusal {
    fn message(self) -> String {
        match self {
            Self::Unable(message) | Self::Failed(message) => message,
        }
    }
}

fn ask<T: DeserializeOwned>(
    device: &Device,
    arguments: &'static str,
    request: &impl Serialize,
    run: &impl Run,
) -> Result<T, Refusal> {
    #[derive(Deserialize)]
    struct Failure {
        error: Reason,
    }
    #[derive(Deserialize)]
    struct Reason {
        kind: String,
        message: String,
    }
    #[derive(Deserialize)]
    struct Success<T> {
        data: T,
    }
    /// The last line that reads as a `T`: a login shell may print others.
    fn last<T: DeserializeOwned>(output: &[u8]) -> Option<T> {
        output
            .split(|byte| *byte == b'\n')
            .rev()
            .find_map(|line| serde_json::from_slice(line).ok())
    }

    let name = &device.name;
    let unreachable = || Refusal::Failed(format!("{name} couldn't be reached."));
    let request = serde_json::to_vec(request).map_err(|_| unreachable())?;
    let output = run(device, arguments, request).map_err(|_| unreachable())?;
    if output.success {
        return last::<Success<T>>(&output.stdout)
            .map(|success| success.data)
            .ok_or_else(|| Refusal::Failed(format!("{name} gave an answer cagents can't read.")));
    }
    let failure = last::<Failure>(&output.stderr).map(|failure| failure.error);
    if output.exit_code == Some(255) && failure.is_none() && never_connected(&output.stderr) {
        return Err(Refusal::Unable(format!("{name} couldn't be reached.")));
    }
    match (output.exit_code, failure) {
        (Some(2), Some(reason)) if reason.kind == "usage" => {
            Err(Refusal::Unable(format!("Update cagents on {name} first.")))
        }
        (_, Some(reason)) if reason.message == OLDER => Err(Refusal::Unable(format!(
            "cagents on {name} is too old to change what the phone may do there. Update it, or \
             remove the phone there."
        ))),
        (Some(126 | 127), None) => Err(Refusal::Unable(format!("cagents isn't on {name}."))),
        (_, Some(reason)) => Err(Refusal::Failed(format!(
            "{name}: {}",
            said(&reason.message)
        ))),
        // SSH's own failure among them.
        _ => Err(unreachable()),
    }
}

/// Whether SSH ended by saying it never connected. One that ends otherwise
/// may have run the command before its connection was lost.
fn never_connected(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr)
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .is_some_and(|line| {
            line.starts_with("ssh: connect to host ")
                || line.starts_with("ssh: Could not resolve hostname ")
        })
}

/// What a device said, as it may be shown: one short line that can't pose as
/// anything else.
fn said(message: &str) -> String {
    message
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
        })
        .take(MAX_REASON)
        .collect()
}

/// This computer, as it introduces phones.
#[derive(Clone, Copy)]
pub struct Here<'a> {
    /// See [`path`].
    pub path: &'a Path,
    pub keys: &'a AuthorizedKeys,
    /// The saved devices; see [`crate::device::known`].
    pub known: &'a [(DeviceId, Device)],
    /// The fingerprint of its SSH host key, which no device can have.
    pub host_key: Option<&'a str>,
}

/// The phone with this key fingerprint, and what it may do here now. An ability
/// only a newer cagents knows, which the person can't have been told of here,
/// isn't passed on.
fn allowed_here(
    daemon: &mut impl AccessRecord,
    keys: &AuthorizedKeys,
    phone: &str,
) -> Result<(pairing::Phone, Allowed), String> {
    let lines = keys
        .phones()
        .map_err(|error| format!("Couldn't read {}: {error}", keys.path().display()))?;
    phones::paired(daemon, lines)?
        .into_iter()
        .find(|paired| paired.phone.key.fingerprint() == phone)
        .and_then(|paired| Some((paired.phone, paired.allowed?.both(&Allowed::asked()))))
        .ok_or_else(|| "The phone is no longer allowed on this computer.".into())
}

/// Has `offer`'s device let in the phone with this key fingerprint, with
/// what it may do here now. With `repeat`, only has one that waits allow the
/// phone no more than that.
///
/// Returns what the phone may do there if that is less, which is for the
/// person to allow.
fn introduce(
    here: Here<'_>,
    daemon: &mut impl AccessRecord,
    phone: &str,
    offer: &Offer,
    repeat: bool,
    run: &impl Run,
) -> Result<Option<Present>, String> {
    let Here {
        path,
        keys,
        known,
        host_key,
    } = here;
    let name = &offer.device.name;
    let chosen = now_ms();
    // The daemon refuses an agent here, before anything is written.
    phones::recorded(daemon)?;
    let _asking = asking(path, offer.id)?;
    // Removing the phone comes either before this, which then sees it, or
    // after the device is noted as asked, and withdraws that too.
    let changing = changing_phones(path)?;
    let (known_as, allowed) = allowed_here(daemon, keys, phone)?;
    if !known_as.key.is_ed25519() {
        return Err(format!("This phone's key can't be used on {name}."));
    }
    let anew = Introductions::update(path, |introductions| {
        let before = introductions
            .introduction(phone, offer.id)
            .map(|to| to.state.clone());
        if repeat && before != Some(State::Waiting) {
            return Ok(None);
        }
        if introductions.received.contains(phone) {
            return Err("Another computer let this phone in here. Pair it here first.".into());
        }
        let given = introductions
            .given
            .entry(phone.to_owned())
            .or_insert_with(|| Given {
                name: String::new(),
                key: known_as.key.openssh(),
                devices: BTreeMap::new(),
            });
        given.name.clone_from(&known_as.name);
        let anew = before.is_none();
        given.devices.insert(
            offer.id,
            Introduction {
                device: offer.device.clone(),
                // It may still allow what it was asked to before.
                state: if anew { State::Asked } else { State::Waiting },
                asked: Some(now_ms()),
            },
        );
        Ok(Some(anew))
    })?;
    let Some(anew) = anew else {
        return Ok(None);
    };
    drop(changing);
    let not_asked = |error: String| {
        if anew {
            let _ = Introductions::update(path, |introductions| {
                introductions.forget(phone, offer.id);
                Ok(())
            });
        }
        error
    };
    let mut request = IntroduceRequest {
        version: TOKENS,
        device: offer.id,
        key: known_as.key.openssh(),
        name: known_as.name.clone(),
        allowed,
        token: offer.token.filter(|_| !repeat),
        repeat,
    };
    let ask_with = |request: &IntroduceRequest| {
        ask::<Received>(&offer.device, INTRODUCE, request, run).map_err(|refusal| match refusal {
            Refusal::Unable(message) => not_asked(message),
            Refusal::Failed(message) => message,
        })
    };
    let mut answer = ask_with(&request)?;
    // Asked once more, for the person who just chose this: not once this
    // computer slept meanwhile, or they chose otherwise.
    if answer.first
        && !repeat
        && request.token.is_none()
        && u128::from(now_ms().abs_diff(chosen)) < LATE.as_millis()
        && allowed_here(daemon, keys, phone).is_ok_and(|(_, now)| now == request.allowed)
    {
        request.token = answer.present.map(|present| present.token);
        answer = ask_with(&request)?;
    }
    let reach = answer
        .reach
        .usable()
        .map_err(|reason| format!("{name}: {reason}"))?;
    if host_key == Some(reach.host_key.as_str()) {
        return Err(format!("{name} has this computer's own SSH host key."));
    }
    let Some(present) = answer.present else {
        return Err(format!("{name} gave an answer cagents can't read."));
    };
    let more = present
        .allowed
        .as_ref()
        .is_some_and(|there| !request.allowed.includes(there));
    if more && !(anew && answer.known) {
        return Err(format!(
            "The phone was also paired with {name} itself, and may do more there than you \
             allowed. Remove it there, or allow it less there."
        ));
    }
    if answer.refused {
        Introductions::update(path, |introductions| {
            if let Some(to) = introductions.introduction(phone, offer.id)
                && to.state == State::Asked
            {
                to.state = State::Waiting;
            }
            Ok(())
        })?;
        return Ok(Some(present));
    }
    // One that did as it was asked goes on waiting if the person has chosen
    // otherwise since.
    let _changing = if anew {
        None
    } else {
        let changing = changing_phones(path)?;
        if allowed_here(daemon, keys, phone)?.1 != request.allowed {
            return Err(format!(
                "What the phone may do was changed before {name} answered."
            ));
        }
        Some(changing)
    };
    Introductions::update(path, |introductions| {
        // Two computers a phone can't tell apart: one may be posing as the
        // other. One no longer saved isn't told to a phone.
        let twin = introductions.given.values().find_map(|given| {
            given.devices.iter().find_map(|(id, to)| {
                let State::Introduced(other) = &to.state else {
                    return None;
                };
                let (_, saved) = known.iter().find(|(known, _)| known == id)?;
                (*id != offer.id && other.host_key == reach.host_key).then(|| saved.name.clone())
            })
        });
        if let Some(twin) = twin {
            return Err(format!("{name} has the same SSH host key as {twin}."));
        }
        match introductions.introduction(phone, offer.id) {
            Some(to) if matches!(to.state, State::Asked | State::Waiting) => {
                to.state = State::Introduced(reach);
                to.asked = None;
                Ok(None)
            }
            _ => Err(format!("The phone was removed before {name} answered.")),
        }
    })
}

/// Has each of `offers` let in the phone with this key fingerprint, all at
/// the same time. Returns what to say of those that didn't.
pub fn introduce_all<D: AccessRecord>(
    here: Here<'_>,
    daemon: impl Fn() -> Result<D, String> + Sync,
    phone: &str,
    offers: &[Offer],
    run: &impl Run,
) -> Vec<String> {
    let daemon = &daemon;
    thread::scope(|scope| {
        let asked: Vec<_> = offers
            .iter()
            .map(|offer| {
                let introduced =
                    scope.spawn(move || introduce(here, &mut daemon()?, phone, offer, false, run));
                (offer, introduced)
            })
            .collect();
        asked
            .into_iter()
            .filter_map(|(offer, introduced)| {
                let name = &offer.device.name;
                match introduced
                    .join()
                    .unwrap_or_else(|_| Err(format!("{name} couldn't be asked.")))
                {
                    Ok(None) => None,
                    Ok(Some(_)) => Some(format!(
                        "What the phone may do on {name} was changed since. See what that is \
                         now, and allow it there again if you still want to."
                    )),
                    Err(error) => Some(error),
                }
            })
            .collect()
    })
}

/// Does `work`, which removes this phone here, and notes that the devices it
/// was introduced to, or that were asked to let it in, are to remove it too:
/// [`withdraw_left`] has them do it.
pub fn remove<D: AccessRecord>(
    path: Option<&Path>,
    mut daemon: Result<D, String>,
    phone: &str,
    work: impl FnOnce(Result<D, String>) -> Result<(), String>,
) -> Result<(), String> {
    // An agent changes nothing here. Without a daemon that answers, the
    // phone's line goes all the same, and so does what followed from it.
    let refused = daemon
        .as_mut()
        .is_ok_and(|daemon| daemon.refusal().is_some());
    let Some(path) = path.filter(|_| !refused) else {
        return work(daemon);
    };
    let _changing = changing_phones(path).ok();
    let withdrawn = |removed: bool| {
        Introductions::update(path, |introductions| {
            // Until it is removed here, it is still one introduced here.
            if removed {
                introductions.received.remove(phone);
            }
            introductions.note(phone, None, true);
            if let Some(given) = introductions.given.get_mut(phone) {
                for to in given.devices.values_mut() {
                    to.state = State::Withdrawing;
                }
            }
            Ok(())
        })
    };
    // Before, so that being cut off here loses none; and after, for one asked
    // meanwhile, which stops once the phone isn't allowed here.
    let _ = withdrawn(false);
    work(daemon)?;
    withdrawn(true).map_err(|error| {
        let Ok(kept) = Introductions::load(path) else {
            return format!(
                "The phone can no longer connect here, but it may still be allowed elsewhere. \
                 {error}"
            );
        };
        let devices: Vec<_> = kept
            .given
            .get(phone)
            .into_iter()
            .flat_map(|given| given.devices.values())
            .map(|to| to.device.name.as_str())
            .collect();
        if devices.is_empty() {
            return format!("The phone can no longer connect. {error}");
        }
        // See `Introductions::caught_up`.
        format!(
            "The phone can no longer connect here. It may still be allowed on {}, until the \
             cagents app, while it is open, has had it removed there. {error}",
            devices.join(", ")
        )
    })
}

/// Has the devices that may still let in a phone the person removed (only
/// `phone`, if given) remove it, all at the same time.
pub fn withdraw_left(
    path: &Path,
    phone: Option<&str>,
    known: &[(DeviceId, Device)],
    run: &impl Run,
) -> Result<Withdrawal, String> {
    let left: Vec<Left> = Introductions::load(path)?
        .left()
        .into_iter()
        .filter(|left| {
            left.what == Unsettled::Removal && phone.is_none_or(|phone| left.phone == phone)
        })
        .collect();
    Ok(ask_each(left, |left| {
        withdraw(path, left, known, |kept| kept, run)
    }))
}

/// Has every device [`Introductions::left`] names allow a phone no more than
/// the person last chose, all at the same time.
pub fn ask_left<D: AccessRecord>(
    here: Here<'_>,
    daemon: impl Fn() -> Result<D, String> + Sync,
    run: &impl Run,
) -> Result<Withdrawal, String> {
    let caught_up = |kept: Introductions| kept.caught_up(&daemon, here.keys);
    let left = caught_up(Introductions::load(here.path)?).left();
    Ok(ask_each(left, |left| match left.what {
        Unsettled::Removal => withdraw(here.path, left, here.known, caught_up, run),
        Unsettled::AllowedAgain => introduce_again(here, &mut daemon()?, left, run),
    }))
}

/// How a device that answered stands to what the person last chose.
enum Outcome {
    Settled,
    /// It has the phone paired with itself, and keeps it.
    Separate,
    Less(Present),
}

fn ask_each(left: Vec<Left>, ask: impl Fn(&Left) -> Result<Outcome, String> + Sync) -> Withdrawal {
    let ask = &ask;
    thread::scope(|scope| {
        let asked: Vec<_> = left
            .into_iter()
            .map(|left| {
                let of = left.clone();
                (left, scope.spawn(move || ask(&of)))
            })
            .collect();
        let mut withdrawal = Withdrawal::default();
        for (left, answered) in asked {
            match answered
                .join()
                .unwrap_or_else(|_| Err(format!("{} couldn't be asked.", left.device)))
            {
                Ok(Outcome::Settled) => {}
                Ok(Outcome::Separate) => withdrawal.separate.push(left),
                Ok(Outcome::Less(present)) => withdrawal.less.push((left, present)),
                Err(why) => withdrawal.left.push((left, why)),
            }
        }
        withdrawal
    })
}

/// Stops asking a device, which may still allow the phone what it did. One the
/// phone was let in on again is still asked to remove it once the phone is
/// removed here.
pub fn forget(path: &Path, left: &Left) -> Result<(), String> {
    Introductions::update(path, |introductions| {
        match left.what {
            Unsettled::Removal => introductions.forget_withdrawing(left),
            Unsettled::AllowedAgain => {
                if let Some(to) = introductions.introduction(&left.phone, left.id)
                    && to.state == State::Waiting
                {
                    to.state = State::Asked;
                }
            }
        }
        Ok(())
    })
}

fn introduce_again(
    here: Here<'_>,
    daemon: &mut impl AccessRecord,
    left: &Left,
    run: &impl Run,
) -> Result<Outcome, String> {
    let mut introductions = Introductions::load(here.path)?;
    let Some(to) = introductions.introduction(&left.phone, left.id) else {
        return Ok(Outcome::Settled);
    };
    let saved = here.known.iter().find(|(id, _)| *id == left.id);
    let offer = Offer {
        id: left.id,
        device: saved.map_or(&to.device, |(_, device)| device).clone(),
        token: None,
    };
    let less = introduce(here, daemon, &left.phone, &offer, true, run)?;
    Ok(less.map_or(Outcome::Settled, Outcome::Less))
}

/// Has a device remove a phone, if it still is to by what is kept once
/// `caught_up`.
fn withdraw(
    path: &Path,
    left: &Left,
    known: &[(DeviceId, Device)],
    caught_up: impl FnOnce(Introductions) -> Introductions,
    run: &impl Run,
) -> Result<Outcome, String> {
    let _asking = asking(path, left.id)?;
    // It may have been withdrawn, or allowed again, while this waited.
    let introductions = caught_up(Introductions::load(path)?);
    let Some((given, to)) = introductions
        .given
        .get(&left.phone)
        .and_then(|given| Some((given, given.devices.get(&left.id)?)))
        .filter(|(_, to)| to.state == State::Withdrawing)
    else {
        return Ok(Outcome::Settled);
    };
    // Noted now, if it wasn't. While it can't be, the device is asked anyway.
    let _ = Introductions::update(path, |introductions| {
        if let Some(to) = introductions.introduction(&left.phone, left.id) {
            to.state = State::Withdrawing;
        }
        Ok(())
    });
    let device = known
        .iter()
        .find(|(id, _)| *id == left.id)
        .map_or(&to.device, |(_, device)| device);
    let request = WithdrawRequest {
        version: VERSION,
        device: left.id,
        key: given.key.clone(),
    };
    let answer: Withdrawn = ask(device, WITHDRAW, &request, run).map_err(Refusal::message)?;
    // Cut off as it was asked, one from before tokens may let the phone in
    // only after this.
    if answer.token.is_none()
        && !answer.removed
        && !answer.allowed
        && to
            .asked
            .is_some_and(|asked| u128::from(now_ms().abs_diff(asked)) < LATE.as_millis())
    {
        return Err(format!(
            "{} may still be letting the phone in. Ask it again in two minutes.",
            device.name
        ));
    }
    Introductions::update(path, |introductions| {
        introductions.forget_withdrawing(left);
        if let Some(token) = answer.token {
            let devices = introductions.removed.entry(left.phone.clone()).or_default();
            devices.insert(left.id, token);
        }
        Ok(())
    })
    .map_err(|error| {
        format!(
            "{} was asked to remove it, and is asked again until that can be saved. {error}",
            device.name
        )
    })?;
    Ok(if !answer.removed && answer.allowed {
        Outcome::Separate
    } else {
        Outcome::Settled
    })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |now| now.as_millis().try_into().unwrap_or(u64::MAX))
}

/// What tells one version of a file from another without reading it.
type Stamp = Option<(u64, i64, i64, u64)>;

fn stamp(path: &Path) -> Stamp {
    let file = std::fs::metadata(path).ok()?;
    Some((file.ino(), file.mtime(), file.mtime_nsec(), file.len()))
}

/// Follows which computers to tell a phone of.
pub struct Computers {
    phone: Option<String>,
    read: Option<[Stamp; 2]>,
}

impl Computers {
    /// Those for the phone that makes `claim`. Only a phone its line names
    /// can be told apart from others.
    pub fn of(claim: &Claim) -> Self {
        Self {
            phone: match claim {
                Claim::Phone(phone) => Some(phone.clone()),
                Claim::Unnamed(_) => None,
            },
            read: None,
        }
    }

    /// All of them, if they may have changed since this last read them. What
    /// can't be read tells a phone nothing.
    pub fn changed(&mut self) -> Option<Vec<IntroducedComputer>> {
        let devices = crate::device::configuration_path().ok()?;
        self.changed_in(&path()?, &devices, crate::device::known)
    }

    fn changed_in(
        &mut self,
        path: &Path,
        devices: &Path,
        known: impl FnOnce() -> io::Result<Vec<(DeviceId, Device)>>,
    ) -> Option<Vec<IntroducedComputer>> {
        let phone = self.phone.as_deref()?;
        // Before reading, so that a change meanwhile is read next time.
        let now = [stamp(path), stamp(devices)];
        if self.read.replace(now) == Some(now) {
            return None;
        }
        let introductions = Introductions::load(path).ok()?;
        Some(introductions.computers(phone, &known().ok()?))
    }
}

#[cfg(test)]
#[path = "introductions_tests.rs"]
mod tests;
