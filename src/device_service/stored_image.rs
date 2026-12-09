//! A device window's read of an image in the device's own store, answered
//! with the bytes or with why the store has none, so the window can say why
//! as this computer's store would. An older device answers only
//! [`super::Operation::ReadImageAsset`], whose refusal is words alone.
use serde::{Deserialize, Serialize};

use crate::{
    chat::{ImageReference, attachment_assets::ReadError},
    terminal_ipc::capabilities::Capability,
};

/// Read the image `reference` names from the device's store, within
/// [`super::MAX_DEVICE_IMAGE_BYTES`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub reference: ImageReference,
}

impl crate::terminal_ipc::named::Operation for Request {
    const CAPABILITY: Capability = Capability::DeviceReadImageAsset;
    type Reply = Result<Vec<u8>, ReadError>;
}

/// The device's answer to `request`.
#[cfg(feature = "host")]
pub fn execute(request: &Request) -> Result<Vec<u8>, ReadError> {
    crate::chat::attachment_assets::read(&request.reference, super::MAX_DEVICE_IMAGE_BYTES)
}

/// Why [`read`] has no image.
#[cfg(feature = "ui")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The device's store has none, for the reason it gave.
    Store(ReadError),
    /// The device answered with something other than an image.
    Unexpected,
    /// The device wasn't reached or refused the request, or, being older,
    /// said why only in these words.
    Failed(String),
}

#[cfg(feature = "ui")]
impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// The encoded bytes of the image `reference` names, from the store of the
/// device this process works on.
#[cfg(feature = "ui")]
pub fn read(reference: &ImageReference) -> Result<Vec<u8>, Failure> {
    let describe = |error: crate::control::ControlError| Failure::Failed(error.to_string());
    let mut client = super::connect_described(
        crate::agent_execution::Authority::from_environment(),
        crate::control::daemon_autostart_disabled(),
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        super::ready_client,
        describe,
    )?;
    let request = Request {
        reference: reference.clone(),
    };
    match client.read_image_asset(request).map_err(describe)? {
        Some(read) => read.map_err(Failure::Store),
        None => match client
            .device_operation(super::Operation::ReadImageAsset {
                reference: reference.clone(),
            })
            .map_err(describe)?
        {
            super::Reply::Image(bytes) => Ok(bytes),
            _ => Err(Failure::Unexpected),
        },
    }
}
