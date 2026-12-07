//! The phone's push registration: `notifications.register` and
//! `notifications.unregister`, and what the welcome offers for them. The
//! daemon's push wake worker reads what these save.

use std::path::Path;

use base64::Engine as _;
use cagents::mobile::{
    pairing::AuthorizedKeys,
    push::{self, CHALLENGE_BYTES, Refusal, VapidKey},
};
use cagents_mobile_api as api;

const BASE64: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;

/// What one connection offers for push wake: this computer's VAPID key and
/// the challenge the phone signs to register.
pub(super) struct Offer {
    vapid: String,
    challenge: [u8; CHALLENGE_BYTES],
}

impl Offer {
    /// The offer for a new connection, the VAPID key made on first need.
    /// `None` when the key can't be read or saved, and the phone isn't
    /// offered push wake.
    pub(super) fn new() -> Option<Self> {
        let key = VapidKey::load_or_create(&push::vapid_path()?).ok()?;
        Some(Self {
            vapid: key.public(),
            challenge: push::challenge()?,
        })
    }

    pub(super) fn welcome(&self) -> api::PushKey {
        api::PushKey {
            vapid: self.vapid.clone(),
            challenge: BASE64.encode(self.challenge),
        }
    }
}

/// A request for push wake on a connection that wasn't offered it.
fn not_offered() -> api::Error {
    unavailable("This computer can't wake phones; update cagents on it.")
}

pub(super) fn register(
    offer: Option<&Offer>,
    phone: &str,
    endpoint: &str,
    p256dh: &str,
    auth: &str,
    signature: &str,
) -> Result<(), api::Error> {
    let offer = offer.ok_or_else(not_offered)?;
    let keys = AuthorizedKeys::of_user()
        .map_err(|_| unavailable("Could not find this computer's phone pairings."))?;
    let path = push::enrolments_path()
        .ok_or_else(|| unavailable("Could not find this computer's settings."))?;
    register_in(
        &keys,
        &path,
        &offer.challenge,
        phone,
        endpoint,
        p256dh,
        auth,
        signature,
    )
}

#[allow(clippy::too_many_arguments)]
fn register_in(
    keys: &AuthorizedKeys,
    path: &Path,
    challenge: &[u8; CHALLENGE_BYTES],
    phone: &str,
    endpoint: &str,
    p256dh: &str,
    auth: &str,
    signature: &str,
) -> Result<(), api::Error> {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    push::register(
        keys, path, challenge, phone, endpoint, p256dh, auth, signature, now_ms,
    )
    .map_err(refused)
}

pub(super) fn unregister(
    offer: Option<&Offer>,
    phone: &str,
    signature: &str,
) -> Result<(), api::Error> {
    let offer = offer.ok_or_else(not_offered)?;
    let keys = AuthorizedKeys::of_user()
        .map_err(|_| unavailable("Could not find this computer's phone pairings."))?;
    let path = push::enrolments_path()
        .ok_or_else(|| unavailable("Could not find this computer's settings."))?;
    push::unregister(&keys, &path, &offer.challenge, phone, signature).map_err(refused)
}

fn refused(refusal: Refusal) -> api::Error {
    match refusal {
        Refusal::NotPaired => error(
            api::ErrorCode::NotFound,
            "This phone isn't paired with this computer.",
        ),
        Refusal::NotSigned => error(
            api::ErrorCode::NotAllowed,
            "This phone's signature doesn't match its pairing.",
        ),
        Refusal::Invalid(message) => error(api::ErrorCode::BadRequest, message),
        Refusal::Unavailable(message) => unavailable(&message),
    }
}

fn unavailable(message: &str) -> api::Error {
    error(api::ErrorCode::Unavailable, message)
}

fn error(code: api::ErrorCode, message: &str) -> api::Error {
    api::Error {
        open_url: None,
        code,
        message: message.into(),
    }
}

#[cfg(test)]
#[path = "push_tests.rs"]
mod tests;
