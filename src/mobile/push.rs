//! Waking a paired phone with Web Push (RFC 8030), so its app can fetch what
//! changed over its own connection and post its own notifications.
//!
//! A wake carries nothing about the computer's agents: the push service sees
//! only that this computer woke a phone, and when. The phone registers an
//! endpoint with its push distributor, such as the embedded FCM distributor,
//! and hands it here with the keys the payload is encrypted to (RFC 8291).
//! This computer signs each push with its own VAPID key (RFC 8292), which the
//! distributor binds the endpoint to, so nobody else can push to it.
//!
//! What is kept, privately beside the relay settings: the VAPID key, and per
//! paired phone the endpoint, its keys and the pairing it was registered
//! under. Revoking or re-pairing the phone ends its registration.

use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use url::Url;

use super::pairing::{AuthorizedKeys, PublicKey, SignatureError};

const BASE64: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;
/// The longest endpoint accepted. FCM's are about 200 bytes.
pub const MAX_ENDPOINT: usize = 1024;
pub(super) const MAX_FILE: u64 = 64 * 1024;
/// Phones one computer wakes at most; registering another replaces those
/// no longer paired, or else the oldest.
const MAX_PHONES: usize = 8;

/// One phone's push registration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enrolment {
    /// The phone's SSH key fingerprint, as `authorized_keys` pairs it.
    pub phone: String,
    /// The pairing it was registered under. A phone paired again gets a new
    /// one, which ends this registration.
    pub generation: uuid::Uuid,
    pub endpoint: Url,
    /// The phone's P-256 public key, uncompressed, base64url.
    pub p256dh: String,
    /// The phone's 16-byte authentication secret, base64url.
    pub auth: String,
    pub registered_at_ms: u64,
}

impl Enrolment {
    /// The decoded subscription keys. Checked when the phone registers.
    pub fn keys(&self) -> Result<([u8; 65], [u8; 16]), &'static str> {
        subscription_keys(&self.p256dh, &self.auth)
    }
}

/// Every phone registered for wakes. A newer cagents may have saved more, as
/// before going back to this one, which leaves these phones to be woken still.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Enrolments {
    pub phones: Vec<Enrolment>,
}

pub fn enrolments_path() -> Option<PathBuf> {
    crate::instance::project_dirs().map(|dirs| dirs.config_dir().join("mobile-push.json"))
}

pub fn vapid_path() -> Option<PathBuf> {
    crate::instance::project_dirs().map(|dirs| dirs.config_dir().join("mobile-push-vapid.key"))
}

impl Enrolments {
    pub fn load(path: &Path) -> Result<Self, &'static str> {
        const INVALID: &str = "Phone push registrations are invalid";
        let bytes = match read_private(path) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(Self::default()),
            Err(_) => return Err("Could not read phone push registrations"),
        };
        serde_json::from_slice(&bytes).map_err(|_| INVALID)
    }

    /// Change the registrations under a lock, saving them only when they
    /// changed.
    pub fn update<T>(
        path: &Path,
        change: impl FnOnce(&mut Self) -> T,
    ) -> Result<(Self, T), &'static str> {
        let directory = path.parent().ok_or("Cannot find the settings directory")?;
        prepare_directory(directory)?;
        let _lock = crate::instance::owned_lock(&path.with_extension("lock"), libc::LOCK_EX)
            .map_err(|_| "Could not lock phone push registrations")?;
        let previous = Self::load(path)?;
        let mut next = previous.clone();
        let result = change(&mut next);
        if next != previous {
            let encoded = serde_json::to_vec(&next)
                .map_err(|_| "Could not encode phone push registrations")?;
            write_private(path, &encoded).map_err(|_| "Could not save phone push registrations")?;
        }
        Ok((next, result))
    }
}

/// Why a phone's registration was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The fingerprint names no phone paired with this computer.
    NotPaired,
    /// The signature isn't that phone's over this connection's challenge.
    NotSigned,
    /// The endpoint, keys or signature are malformed.
    Invalid(&'static str),
    /// The computer could not read or save its pairings or registrations.
    Unavailable(String),
}

/// The random bytes a phone signs to prove which paired phone it is, new
/// for each connection.
pub const CHALLENGE_BYTES: usize = 32;
const REGISTER: &str = "cagents-push-register-v1";
const UNREGISTER: &str = "cagents-push-unregister-v1";

/// A new challenge for one connection.
pub fn challenge() -> Option<[u8; CHALLENGE_BYTES]> {
    let mut challenge = [0u8; CHALLENGE_BYTES];
    getrandom::fill(&mut challenge).ok()?;
    Some(challenge)
}

/// What a phone signs to register: each part an SSH string (its length as
/// four big-endian bytes, then its bytes), in this order.
pub fn register_proof(
    challenge: &[u8; CHALLENGE_BYTES],
    phone: &str,
    endpoint: &str,
    p256dh: &str,
    auth: &str,
) -> Vec<u8> {
    ssh_strings(&[
        REGISTER.as_bytes(),
        challenge,
        phone.as_bytes(),
        endpoint.as_bytes(),
        p256dh.as_bytes(),
        auth.as_bytes(),
    ])
}

/// What a phone signs to unregister, as [`register_proof`] lays it out.
pub fn unregister_proof(challenge: &[u8; CHALLENGE_BYTES], phone: &str) -> Vec<u8> {
    ssh_strings(&[UNREGISTER.as_bytes(), challenge, phone.as_bytes()])
}

fn ssh_strings(parts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(parts.iter().map(|part| 4 + part.len()).sum());
    for part in parts {
        out.extend_from_slice(&(part.len() as u32).to_be_bytes());
        out.extend_from_slice(part);
    }
    out
}

/// The restricted phone key `phone` names, when `signature` (an SSH
/// signature blob in base64url) is that key's over `proof`. Only the
/// pairings' own keys are trusted, never one the phone sends.
fn signed_by(
    keys: &AuthorizedKeys,
    phone: &str,
    proof: &[u8],
    signature: &str,
) -> Result<PublicKey, Refusal> {
    const MALFORMED: &str = "The signature isn't an SSH signature";
    let signature = BASE64
        .decode(signature.trim_end_matches('='))
        .map_err(|_| Refusal::Invalid(MALFORMED))?;
    let paired = keys
        .phones()
        .map_err(|_| Refusal::Unavailable("Could not read phone pairings".into()))?
        .into_iter()
        .find(|paired| paired.restricted && paired.key.fingerprint() == phone)
        .ok_or(Refusal::NotPaired)?;
    match paired.key.verify(proof, &signature) {
        Ok(()) => Ok(paired.key),
        Err(SignatureError::Malformed) => Err(Refusal::Invalid(MALFORMED)),
        Err(SignatureError::Wrong) => Err(Refusal::NotSigned),
    }
}

/// Register `phone` to be woken at `endpoint`, replacing its earlier
/// registration, when `signature` proves the caller holds that paired
/// phone's key: it signs [`register_proof`] of this connection's
/// `challenge`.
#[allow(clippy::too_many_arguments)]
pub fn register(
    keys: &AuthorizedKeys,
    path: &Path,
    challenge: &[u8; CHALLENGE_BYTES],
    phone: &str,
    endpoint: &str,
    p256dh: &str,
    auth: &str,
    signature: &str,
    now_ms: u64,
) -> Result<(), Refusal> {
    let url = push_endpoint(endpoint).map_err(Refusal::Invalid)?;
    subscription_keys(p256dh, auth).map_err(Refusal::Invalid)?;
    let proof = register_proof(challenge, phone, endpoint, p256dh, auth);
    let key = signed_by(keys, phone, &proof, signature)?;
    enrol(keys, path, &key, url, p256dh, auth, now_ms)
}

/// Register the paired phone `key` to be woken at `endpoint`. Its
/// registration lasts only as long as that pairing.
pub fn enrol(
    keys: &AuthorizedKeys,
    path: &Path,
    key: &PublicKey,
    endpoint: Url,
    p256dh: &str,
    auth: &str,
    now_ms: u64,
) -> Result<(), Refusal> {
    let phone = key.fingerprint();
    let generation = keys
        .prepare_notification_phone(key)
        .map_err(Refusal::Unavailable)?;
    let enrolment = Enrolment {
        phone: phone.clone(),
        generation,
        endpoint,
        p256dh: p256dh.to_owned(),
        auth: auth.to_owned(),
        registered_at_ms: now_ms,
    };
    Enrolments::update(path, |enrolments| {
        enrolments.phones.retain(|other| other.phone != phone);
        if enrolments.phones.len() >= MAX_PHONES {
            enrolments
                .phones
                .retain(|other| still_paired(keys, other) != Ok(false));
        }
        if enrolments.phones.len() >= MAX_PHONES {
            enrolments.phones.remove(0);
        }
        enrolments.phones.push(enrolment);
    })
    .map(drop)
    .map_err(|error| Refusal::Unavailable(error.into()))
}

/// Stop waking `phone`, when `signature` proves the caller holds its key
/// as [`register`] does, over [`unregister_proof`]. Unregistering a phone
/// that isn't registered is not an error.
pub fn unregister(
    keys: &AuthorizedKeys,
    path: &Path,
    challenge: &[u8; CHALLENGE_BYTES],
    phone: &str,
    signature: &str,
) -> Result<(), Refusal> {
    signed_by(keys, phone, &unregister_proof(challenge, phone), signature)?;
    forget(path, phone).map_err(|error| Refusal::Unavailable(error.into()))
}

/// Stop waking `phone`, such as when its pairing is removed. Forgetting a
/// phone that isn't registered is not an error, nor is a computer without
/// registrations.
pub fn forget(path: &Path, phone: &str) -> Result<(), &'static str> {
    if !path.exists() {
        return Ok(());
    }
    Enrolments::update(path, |enrolments| {
        enrolments.phones.retain(|other| other.phone != phone)
    })
    .map(drop)
}

/// Whether `enrolment` still belongs to a phone paired as it was when it
/// registered.
pub fn still_paired(keys: &AuthorizedKeys, enrolment: &Enrolment) -> Result<bool, &'static str> {
    keys.phone_generation(&enrolment.phone)
        .map(|generation| generation == Some(enrolment.generation))
}

/// A push service endpoint: HTTPS to a public host, with no credentials.
pub fn push_endpoint(input: &str) -> Result<Url, &'static str> {
    const INVALID: &str = "The push endpoint must be an HTTPS address on the internet";
    if input.len() > MAX_ENDPOINT
        || input
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(INVALID);
    }
    let url = Url::parse(input).map_err(|_| INVALID)?;
    let valid = url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && super::notify::public_host(&url);
    valid.then_some(url).ok_or(INVALID)
}

/// The phone's public key, an uncompressed P-256 point, and its 16-byte
/// authentication secret, both base64url as the Push API gives them.
pub fn subscription_keys(p256dh: &str, auth: &str) -> Result<([u8; 65], [u8; 16]), &'static str> {
    let decode = |text: &str| BASE64.decode(text.trim_end_matches('='));
    let public: [u8; 65] = decode(p256dh)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .filter(|point: &[u8; 65]| point[0] == 4)
        .filter(|point| p256::PublicKey::from_sec1_bytes(point).is_ok())
        .ok_or("The phone's push key is not a P-256 public key")?;
    let auth: [u8; 16] = decode(auth)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or("The phone's push secret must be 16 bytes")?;
    Ok((public, auth))
}

/// This computer's VAPID key, which signs every push it sends.
pub struct VapidKey(p256::SecretKey);

impl VapidKey {
    /// The saved key, or a new one saved now.
    pub fn load_or_create(path: &Path) -> io::Result<Self> {
        if let Some(key) = Self::load(path)? {
            return Ok(key);
        }
        let directory = path
            .parent()
            .ok_or_else(|| io::Error::other("no settings directory"))?;
        prepare_directory(directory).map_err(io::Error::other)?;
        let _lock = crate::instance::owned_lock(&path.with_extension("lock"), libc::LOCK_EX)?;
        // Another process may have created it while this one waited.
        if let Some(key) = Self::load(path)? {
            return Ok(key);
        }
        let key = loop {
            let mut scalar = [0u8; 32];
            getrandom::fill(&mut scalar).map_err(io::Error::other)?;
            if let Ok(key) = p256::SecretKey::from_slice(&scalar) {
                break key;
            }
        };
        write_private(path, BASE64.encode(key.to_bytes()).as_bytes())?;
        Ok(Self(key))
    }

    /// The saved key, if there is one.
    pub fn load(path: &Path) -> io::Result<Option<Self>> {
        let Some(bytes) = read_private(path)? else {
            return Ok(None);
        };
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid VAPID key");
        let scalar = BASE64.decode(bytes.trim_ascii()).map_err(|_| invalid())?;
        p256::SecretKey::from_slice(&scalar)
            .map(|key| Some(Self(key)))
            .map_err(|_| invalid())
    }

    /// The public key, uncompressed and base64url: what the phone registers
    /// with its distributor, and the `k` of each push's authorization.
    pub fn public(&self) -> String {
        use p256::elliptic_curve::sec1::ToSec1Point as _;
        BASE64.encode(self.0.public_key().to_sec1_point(false).as_bytes())
    }

    pub fn secret(&self) -> &p256::SecretKey {
        &self.0
    }
}

fn prepare_directory(directory: &Path) -> Result<(), &'static str> {
    // Keep permissions on the existing application configuration directory.
    fs::create_dir_all(directory).map_err(|_| "Could not create the settings directory")?;
    crate::secure_file::reject_symlink_components(directory)
        .map_err(|_| "Could not open the settings directory safely")?;
    crate::secure_file::validate_owned_directory(directory)
        .map_err(|_| "Could not open the settings directory safely")
}

/// The contents of a private file of this module's, or of what the daemon
/// keeps of the wakes it sends. `None` where there is none.
pub fn read_private(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let file = match crate::secure_file::open_existing_private_file_readonly(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too large"));
    }
    Ok(Some(bytes))
}

/// Replaces such a file at once, readable by its owner only.
pub fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("no directory"))?;
    let mut file = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o600))
        .tempfile_in(directory)?;
    file.write_all(contents)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    fs::File::open(directory)?.sync_all()
}

#[cfg(test)]
#[path = "push_tests.rs"]
mod tests;
