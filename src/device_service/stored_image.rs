//! A device window's read of an image in the device's own store, a part at
//! a time so the store's own size limit applies rather than one reply's,
//! answered with why the store has none when it hasn't, so the window can
//! say why as this computer's store would. An older device answers only
//! [`super::Operation::ReadImageAsset`]: one reply's worth, refused in words.
use serde::{Deserialize, Serialize};

use crate::{
    chat::{ImageReference, attachment_assets::ReadError},
    terminal_ipc::capabilities::Capability,
};

/// The most a stored image may be, as its store keeps it.
#[cfg(any(feature = "host", feature = "ui"))]
const MAX_IMAGE_BYTES: u64 = crate::chat::attachment_assets::MAX_IMAGE_BYTES;

/// The most image bytes one [`Part`] carries, leaving room in its frame for
/// the reply around them.
pub const PART_BYTES: usize = super::MAX_DEVICE_IMAGE_BYTES;

/// Read the image `reference` names from the device's store, from byte
/// `offset` on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub reference: ImageReference,
    pub offset: u64,
}

/// Up to [`PART_BYTES`] of the image from the request's offset, and how
/// large the whole image is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    pub total: u64,
    pub bytes: Vec<u8>,
}

impl crate::terminal_ipc::named::Operation for Request {
    const CAPABILITY: Capability = Capability::DeviceReadImageAsset;
    type Reply = Result<Part, ReadError>;
}

/// The device's answer to `request`. Each part comes of a whole read the
/// store checks against the image's digest, so parts of one image agree.
#[cfg(feature = "host")]
pub fn execute(request: &Request) -> Result<Part, ReadError> {
    let mut bytes =
        crate::chat::attachment_assets::read(&request.reference, MAX_IMAGE_BYTES as usize)?;
    let total = bytes.len() as u64;
    let start =
        usize::try_from(request.offset).map_or(bytes.len(), |offset| offset.min(bytes.len()));
    bytes.truncate(start.saturating_add(PART_BYTES));
    bytes.drain(..start);
    Ok(Part { total, bytes })
}

/// Why [`read`] has no image.
#[cfg(feature = "ui")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The device's store has none, for the reason it gave.
    Store(ReadError),
    /// The device answered with something other than the image.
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
    let describe = |error| Failure::Failed(super::reader_message(error));
    let mut client = super::connect_described(
        crate::agent_execution::Authority::from_environment(),
        crate::control::daemon_autostart_disabled(),
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        super::ready_client,
        describe,
    )?;
    let parts = assemble(reference, |offset| {
        client
            .read_image_asset(Request {
                reference: reference.clone(),
                offset,
            })
            .map_err(describe)
    })?;
    if let Some(image) = parts {
        return Ok(image);
    }
    match client
        .device_operation(super::Operation::ReadImageAsset {
            reference: reference.clone(),
        })
        .map_err(describe)?
    {
        super::Reply::Image(bytes) if bytes.len() <= super::MAX_DEVICE_IMAGE_BYTES => Ok(bytes),
        _ => Err(Failure::Unexpected),
    }
}

/// The image `reference` names, put together from the parts `part` reads
/// from each offset, or none when the device can't be asked for parts.
#[cfg(feature = "ui")]
fn assemble(
    reference: &ImageReference,
    mut part: impl FnMut(u64) -> Result<Option<Result<Part, ReadError>>, Failure>,
) -> Result<Option<Vec<u8>>, Failure> {
    let mut image = Vec::new();
    let mut expected = None;
    loop {
        let Some(read) = part(image.len() as u64)? else {
            return if expected.is_none() {
                Ok(None)
            } else {
                Err(Failure::Unexpected)
            };
        };
        let Part { total, bytes } = read.map_err(Failure::Store)?;
        let whole = *expected.get_or_insert(total);
        let received = image.len() as u64 + bytes.len() as u64;
        if total != whole
            || whole > MAX_IMAGE_BYTES
            || bytes.len() > PART_BYTES
            || received > whole
            || (bytes.is_empty() && received < whole)
        {
            return Err(Failure::Unexpected);
        }
        if image.is_empty() {
            image.reserve_exact(whole as usize);
        }
        image.extend_from_slice(&bytes);
        if received == whole {
            break;
        }
    }
    if crate::chat::attachment_assets::digest(&image) != reference.sha256 {
        return Err(Failure::Unexpected);
    }
    Ok(Some(image))
}

#[cfg(all(test, feature = "ui"))]
mod tests {
    use super::*;

    fn reference(bytes: &[u8]) -> ImageReference {
        ImageReference {
            id: uuid::Uuid::from_u128(1),
            number: 4,
            device: uuid::Uuid::from_u128(2),
            name: "large.png".into(),
            sha256: crate::chat::attachment_assets::digest(bytes),
            extension: "png".into(),
        }
    }

    #[test]
    fn an_image_larger_than_one_reply_arrives_in_parts() {
        let image: Vec<u8> = (0..PART_BYTES * 2 + 17).map(|byte| byte as u8).collect();
        let reference = reference(&image);
        let mut offsets = Vec::new();
        let read = assemble(&reference, |offset| {
            offsets.push(offset);
            let start = offset as usize;
            let end = (start + PART_BYTES).min(image.len());
            Ok(Some(Ok(Part {
                total: image.len() as u64,
                bytes: image[start..end].to_vec(),
            })))
        })
        .unwrap();
        assert_eq!(read.as_deref(), Some(image.as_slice()));
        assert_eq!(offsets, [0, PART_BYTES as u64, 2 * PART_BYTES as u64]);
    }

    #[test]
    fn a_part_that_disagrees_with_the_image_is_refused() {
        let image = vec![7; 10];
        let reference = reference(&image);
        let whole = |total, bytes: &[u8]| {
            let bytes = bytes.to_vec();
            move |_| {
                Ok(Some(Ok(Part {
                    total,
                    bytes: bytes.clone(),
                })))
            }
        };
        // Short of its total, with nothing more to come.
        let mut short = vec![
            Ok(Some(Ok(Part {
                total: 10,
                bytes: vec![7; 4],
            }))),
            Ok(Some(Ok(Part {
                total: 10,
                bytes: Vec::new(),
            }))),
        ]
        .into_iter();
        assert_eq!(
            assemble(&reference, |_| short.next().unwrap()),
            Err(Failure::Unexpected)
        );
        // More than it said it was.
        assert_eq!(
            assemble(&reference, whole(4, &image)),
            Err(Failure::Unexpected)
        );
        // Other bytes than the stored image's.
        assert_eq!(
            assemble(&reference, whole(10, &[8; 10])),
            Err(Failure::Unexpected)
        );
        // Larger than any stored image.
        assert_eq!(
            assemble(&reference, whole(MAX_IMAGE_BYTES + 1, &image)),
            Err(Failure::Unexpected)
        );
        assert_eq!(
            assemble(&reference, whole(10, &image)),
            Ok(Some(image.clone()))
        );
        // A device that predates parts is asked the older way.
        assert_eq!(assemble(&reference, |_| Ok(None)), Ok(None));
    }
}
