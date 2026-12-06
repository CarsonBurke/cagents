//! The phone's push registration: `notifications.register` and
//! `notifications.unregister`, and the key the welcome names. The daemon's
//! push wake worker reads what these save.

use std::path::Path;

use cagents::mobile::{
    pairing::AuthorizedKeys,
    push::{self, Refusal, VapidKey},
};
use cagents_mobile_api as api;

/// This computer's VAPID key for the welcome, made on first need. `None`
/// when it can't be read or saved, and the phone isn't offered push wake.
pub(super) fn key() -> Option<api::PushKey> {
    let key = VapidKey::load_or_create(&push::vapid_path()?).ok()?;
    Some(api::PushKey {
        vapid: key.public(),
    })
}

pub(super) fn register(
    phone: &str,
    endpoint: &str,
    p256dh: &str,
    auth: &str,
) -> Result<(), api::Error> {
    let keys = AuthorizedKeys::of_user()
        .map_err(|_| unavailable("Could not find this computer's phone pairings."))?;
    let path = push::enrolments_path()
        .ok_or_else(|| unavailable("Could not find this computer's settings."))?;
    register_in(&keys, &path, phone, endpoint, p256dh, auth)
}

pub(super) fn register_in(
    keys: &AuthorizedKeys,
    path: &Path,
    phone: &str,
    endpoint: &str,
    p256dh: &str,
    auth: &str,
) -> Result<(), api::Error> {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    push::register(keys, path, phone, endpoint, p256dh, auth, now_ms).map_err(|refusal| {
        match refusal {
            Refusal::NotPaired => error(
                api::ErrorCode::NotFound,
                "This phone isn't paired with this computer.",
            ),
            Refusal::Invalid(message) => error(api::ErrorCode::BadRequest, message),
            Refusal::Unavailable(message) => unavailable(&message),
        }
    })
}

pub(super) fn unregister(phone: &str) -> Result<(), api::Error> {
    let path = push::enrolments_path()
        .ok_or_else(|| unavailable("Could not find this computer's settings."))?;
    push::unregister(&path, phone).map_err(unavailable)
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
