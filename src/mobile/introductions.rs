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
/// The longest request a device reads.
pub const MAX_REQUEST: usize = 16 * 1024;
/// The most computers a phone is told of, and addresses of each: a phone
/// takes no more.
const MAX_COMPUTERS: usize = 32;
const MAX_HOSTS: usize = 16;
const MAX_USER: usize = 64;
/// How much of a device's own words about a failure is shown.
const MAX_REASON: usize = 200;

/// How long a device whose answer was lost may still be letting the phone in:
/// longer than it is waited for.
const LATE: Duration = Duration::from_secs(120);

const INTRODUCE: &str = "--json mobile introduce";
const WITHDRAW: &str = "--json mobile withdraw";

// ---------------------------------------------------------------------------
// What the two computers say to each other
// ---------------------------------------------------------------------------

/// Asks a device to let a phone in.
#[derive(Serialize, Deserialize)]
struct IntroduceRequest {
    version: u32,
    /// The device meant, which another computer now reached as it isn't.
    device: DeviceId,
    key: String,
    name: String,
    allowed: Allowed,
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

/// A device's answer to being asked to let a phone in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Received {
    #[serde(flatten)]
    pub reach: Reach,
    /// Whether the phone was already paired there on its own.
    pub known: bool,
}

/// A device's answer to being asked to let a phone in no longer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Withdrawn {
    /// False for a phone that wasn't introduced there: it keeps what it has.
    pub removed: bool,
    /// Whether the phone is allowed there still, having been paired there on
    /// its own.
    pub allowed: bool,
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
    /// Phones this computer introduced, by key fingerprint.
    given: BTreeMap<String, Given>,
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
}

/// Where this is kept.
pub fn path() -> Option<PathBuf> {
    crate::instance::project_dirs()
        .map(|directories| directories.data_dir().join("phone-introductions.json"))
}

fn unreadable(error: impl std::fmt::Display) -> String {
    format!("Couldn't read which devices phones were let in on: {error}")
}

impl Introductions {
    pub fn load(path: &Path) -> Result<Self, String> {
        match push::read_private(path).map_err(unreadable)? {
            Some(contents) => serde_json::from_slice(&contents).map_err(unreadable),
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

    /// The names of the devices `phone` was let in on from here, or may have
    /// been.
    pub fn devices(&self, phone: &str) -> Vec<&str> {
        self.given
            .get(phone)
            .into_iter()
            .flat_map(|given| given.devices.values())
            .map(|to| to.device.name.as_str())
            .collect()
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
    /// on and isn't. None for one that another computer introduced here.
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
                        .is_some_and(|to| matches!(to.state, State::Introduced(_)))
                })
            })
            .map(|(id, device)| Offer {
                id: *id,
                device: device.clone(),
            })
            .collect()
    }

    /// Where a phone the person removed may still be let in.
    pub fn left(&self) -> Vec<Left> {
        self.given
            .iter()
            .flat_map(|(phone, given)| {
                given
                    .devices
                    .iter()
                    .filter(|(_, to)| to.state == State::Withdrawing)
                    .map(|(id, to)| Left {
                        phone: phone.clone(),
                        phone_name: given.name.clone(),
                        id: *id,
                        device: to.device.name.clone(),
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
                State::Asked | State::Withdrawing => None,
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
    if version != VERSION {
        return Err("Its cagents is older than the request. Update it.".into());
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
/// A phone paired or allowed here on its own keeps exactly what it has, and
/// [`give_up`] leaves it.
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
    let reach = Reach::of(network())?;
    let command = pairing::bridge_command(cli, &key)?;
    let name = pairing::device_name(&request.name);
    let phone = key.fingerprint();

    let introduced = Introductions::load(path)?.received.contains(&phone);
    let recorded = phones::recorded(&mut daemon)?
        .into_iter()
        .find(|recorded| recorded.phone == phone)
        .map(|recorded| recorded.allowed);
    let paired = keys
        .phones()
        .map_err(|error| format!("Couldn't read {}: {error}", keys.path().display()))?
        .iter()
        .any(|line| line.key == key && standing(line, recorded.clone()).is_some());
    if paired {
        return Ok(Received {
            reach,
            known: !introduced,
        });
    }
    let asked = request.allowed.both(&Allowed::asked());
    let (allowed, known) = match recorded {
        // The person allowed it here, and only its line is missing.
        Some(recorded) if !introduced => (recorded, true),
        _ => (asked, false),
    };
    if !known {
        Introductions::update(path, |introductions| {
            introductions.received.insert(phone.clone());
            Ok(())
        })?;
    }
    phones::pair(&mut daemon, &phone, &allowed, || {
        keys.add_phone(&key, &name, &command)
    })?;
    Ok(Received { reach, known })
}

/// Removes the phone `input` names, if it was introduced here. Also returns
/// that phone.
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
    if !Introductions::load(path)?.received.contains(&phone) {
        let allowed = phones::recorded(&mut daemon)?
            .iter()
            .any(|recorded| recorded.phone == phone);
        let withdrawn = Withdrawn {
            removed: false,
            allowed,
        };
        return Ok((key, withdrawn));
    }
    phones::unpair(Ok(daemon), keys, &key)?;
    Introductions::update(path, |introductions| {
        introductions.received.remove(&phone);
        Ok(())
    })?;
    let withdrawn = Withdrawn {
        removed: true,
        allowed: false,
    };
    Ok((key, withdrawn))
}

/// Does `work`, which pairs or allows this phone here for the person. It is
/// then paired here on its own, whoever introduced it before.
pub fn on_its_own<T>(
    path: Option<&Path>,
    phone: &str,
    work: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    // What the person does here never waits on this file being usable.
    let _changing = path.and_then(|path| changing_phones(path).ok());
    let done = work()?;
    if let Some(path) = path
        && let Err(error) = Introductions::update(path, |introductions| {
            introductions.received.remove(phone);
            Ok(())
        })
    {
        tracing::warn!("{error}");
    }
    Ok(done)
}

// ---------------------------------------------------------------------------
// On the computer the phone paired with
// ---------------------------------------------------------------------------

/// A device a phone can be let in on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub id: DeviceId,
    pub device: Device,
}

/// A device where a phone the person removed may still be let in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Left {
    /// The phone's key fingerprint.
    pub phone: String,
    pub phone_name: String,
    pub id: DeviceId,
    /// The device's name.
    pub device: String,
}

impl Left {
    /// What to say of a device that has the phone paired with itself.
    pub fn paired_separately(&self) -> String {
        format!(
            "Still allowed on {}, where it was paired separately. Remove it there.",
            self.device
        )
    }
}

/// What came of asking devices to remove a phone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Withdrawal {
    /// Those that haven't, and what to say of each.
    pub left: Vec<(Left, String)>,
    /// Those the phone was paired with separately, which keep it and aren't
    /// asked again.
    pub separate: Vec<Left>,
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

/// Has `offer`'s device let in the phone with this key fingerprint, with
/// what it may do here now. An ability only a newer cagents knows, which the
/// person can't have been told of here, isn't passed on.
fn introduce(
    here: Here<'_>,
    daemon: &mut impl AccessRecord,
    phone: &str,
    offer: &Offer,
    run: &impl Run,
) -> Result<(), String> {
    let Here {
        path,
        keys,
        known,
        host_key,
    } = here;
    let name = &offer.device.name;
    // The daemon refuses an agent here, before anything is written.
    phones::recorded(daemon)?;
    let _asking = asking(path, offer.id)?;
    // Removing the phone comes either before this, which then sees it, or
    // after the device is noted as asked, and withdraws that too.
    let changing = changing_phones(path)?;
    let lines = keys
        .phones()
        .map_err(|error| format!("Couldn't read {}: {error}", keys.path().display()))?;
    let (known_as, allowed) = phones::paired(daemon, lines)?
        .into_iter()
        .find(|paired| paired.phone.key.fingerprint() == phone)
        .and_then(|paired| Some((paired.phone, paired.allowed?)))
        .ok_or("The phone is no longer allowed on this computer.")?;
    if !known_as.key.is_ed25519() {
        return Err(format!("This phone's key can't be used on {name}."));
    }
    let anew = Introductions::update(path, |introductions| {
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
        let before = given.devices.insert(
            offer.id,
            Introduction {
                device: offer.device.clone(),
                state: State::Asked,
                asked: Some(now_ms()),
            },
        );
        Ok(before.is_none())
    })?;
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
    let request = IntroduceRequest {
        version: VERSION,
        device: offer.id,
        key: known_as.key.openssh(),
        name: known_as.name.clone(),
        allowed: allowed.both(&Allowed::asked()),
    };
    let answer = match ask::<Received>(&offer.device, INTRODUCE, &request, run) {
        Ok(answer) => answer,
        Err(Refusal::Unable(message)) => return Err(not_asked(message)),
        Err(refusal) => return Err(refusal.message()),
    };
    let reach = answer
        .reach
        .usable()
        .map_err(|reason| format!("{name}: {reason}"))?;
    if host_key == Some(reach.host_key.as_str()) {
        return Err(format!("{name} has this computer's own SSH host key."));
    }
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
            Some(to) if to.state == State::Asked => {
                to.state = State::Introduced(reach);
                to.asked = None;
                Ok(())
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
                    scope.spawn(move || introduce(here, &mut daemon()?, phone, offer, run));
                (offer, introduced)
            })
            .collect();
        asked
            .into_iter()
            .filter_map(|(offer, introduced)| {
                introduced
                    .join()
                    .unwrap_or_else(|_| Err(format!("{} couldn't be asked.", offer.device.name)))
                    .err()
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
        format!(
            "The phone can no longer connect here, but it may still be allowed elsewhere. {error}"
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
        .filter(|left| phone.is_none_or(|phone| left.phone == phone))
        .collect();
    Ok(thread::scope(|scope| {
        let asked: Vec<_> = left
            .into_iter()
            .map(|left| {
                let of = left.clone();
                (left, scope.spawn(move || withdraw(path, &of, known, run)))
            })
            .collect();
        let mut withdrawal = Withdrawal::default();
        for (left, withdrawn) in asked {
            match withdrawn
                .join()
                .unwrap_or_else(|_| Err(format!("{} couldn't be asked.", left.device)))
            {
                Ok(true) => withdrawal.separate.push(left),
                Ok(false) => {}
                Err(why) => withdrawal.left.push((left, why)),
            }
        }
        withdrawal
    }))
}

/// Stops asking a device to remove a phone, which it may still let in.
pub fn forget(path: &Path, left: &Left) -> Result<(), String> {
    Introductions::update(path, |introductions| {
        introductions.forget_withdrawing(left);
        Ok(())
    })
}

/// Returns whether the device still allows the phone, which was paired there
/// separately.
fn withdraw(
    path: &Path,
    left: &Left,
    known: &[(DeviceId, Device)],
    run: &impl Run,
) -> Result<bool, String> {
    let _asking = asking(path, left.id)?;
    // It may have been withdrawn, or allowed again, while this waited.
    let introductions = Introductions::load(path)?;
    let Some((given, to)) = introductions
        .given
        .get(&left.phone)
        .and_then(|given| Some((given, given.devices.get(&left.id)?)))
        .filter(|(_, to)| to.state == State::Withdrawing)
    else {
        return Ok(false);
    };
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
    // Cut off as it was asked, it may let the phone in only after this.
    if !answer.removed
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
    forget(path, left)?;
    Ok(!answer.removed && answer.allowed)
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
