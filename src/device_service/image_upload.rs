//! Images a device window sends from the computer displaying it.
//!
//! The device's daemon reads a client frame of at most
//! [`MAX_CLIENT_FRAME_BYTES`](crate::terminal::ipc::MAX_CLIENT_FRAME_BYTES),
//! so an image travels as parts of at most [`PART_BYTES`], each its own
//! device operation on one connection. The device keeps the parts received
//! so far in memory, bounded in count, bytes and idle time, drops them when
//! that connection ends, and stages the whole image in its own image store,
//! as a local window stages a pasted image, once the last part arrives and
//! its digest matches. The window has already decoded the
//! image within its pixel budget; the device checks what it stores: the
//! provider's size rule, the image type and the bytes the window meant.
use serde::{Deserialize, Serialize};

/// The most image bytes one part carries, within the device's client frame.
pub const PART_BYTES: usize = crate::terminal::ipc::MAX_INPUT_BYTES;

/// The longest name the device keeps for an image, in bytes.
pub const MAX_NAME_BYTES: usize = 255;

/// `name`, cut at a character boundary to at most `limit` bytes.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
pub(super) fn within(name: &str, limit: usize) -> &str {
    let mut end = name.len().min(limit);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

/// One part of an image on its way to the device.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ImagePart {
    /// Names this transfer among the device's uploads; a fresh one per image.
    pub upload: uuid::Uuid,
    /// Whose size rule the image is staged under.
    pub provider: crate::agent::Provider,
    /// What the image was called on the computer sending it.
    pub name: String,
    /// The whole image's length and lowercase SHA-256 digest.
    pub total: u64,
    pub sha256: String,
    /// Where these bytes start in the image.
    pub offset: u64,
    pub bytes: Vec<u8>,
}

#[cfg(feature = "host")]
pub use receive::{expire_idle, forget_connection, receive};

#[cfg(feature = "host")]
mod receive {
    use super::{ImagePart, PART_BYTES};
    use crate::chat::attachment_assets::MAX_IMAGE_BYTES;
    use crate::digest::sha256_hex;
    use std::{
        collections::HashMap,
        sync::{Mutex, PoisonError},
        time::{Duration, Instant},
    };

    /// Uploads the device holds at once, from every window sending to it.
    const MAX_UPLOADS: usize = 4;
    /// What those uploads may hold in memory together.
    const MAX_BUFFERED_BYTES: u64 = 2 * MAX_IMAGE_BYTES;
    /// An upload whose next part has not come by then was abandoned, though
    /// its connection stayed open. Longer than a part may take to arrive,
    /// the client's whole deadline for one request.
    pub(super) const IDLE: Duration =
        crate::control::DEVICE_OPERATION_DEADLINE.saturating_add(Duration::from_secs(30));

    const INTERRUPTED: &str = "The image transfer was interrupted. Attach the image again.";

    struct Upload {
        provider: crate::agent::Provider,
        name: String,
        total: u64,
        sha256: String,
        bytes: Vec<u8>,
        touched: Instant,
    }

    /// A transfer is its connection's: another connection can't continue it,
    /// and it ends with that connection.
    type Key = (u64, uuid::Uuid);

    #[derive(Default)]
    pub(super) struct Uploads(HashMap<Key, Upload>);

    /// What one part completed.
    #[derive(Debug, PartialEq)]
    pub(super) enum Received {
        /// The device holds this many of the image's bytes.
        Part(u64),
        /// The whole image and the digest it was sent with; see
        /// [`Received::checked`].
        Image {
            bytes: Vec<u8>,
            name: String,
            sha256: String,
            max_bytes: u64,
        },
    }

    impl Received {
        /// The image only if its bytes match the digest it was sent with.
        /// Hashing waits for no lock, so other uploads go on meanwhile.
        pub(super) fn checked(self) -> Result<Self, String> {
            if let Self::Image { bytes, sha256, .. } = &self
                && sha256_hex(bytes) != *sha256
            {
                return Err(
                    "The image changed on its way to the device. Attach the image again.".into(),
                );
            }
            Ok(self)
        }
    }

    static UPLOADS: Mutex<Option<Uploads>> = Mutex::new(None);

    /// Takes one part sent on `connection`, and stages the image once it is
    /// whole.
    pub fn receive(
        connection: u64,
        part: ImagePart,
    ) -> Result<crate::device_service::Reply, String> {
        let (received, arm_deadline) = {
            let mut uploads = UPLOADS.lock().unwrap_or_else(PoisonError::into_inner);
            let uploads = uploads.get_or_insert_with(Uploads::default);
            let was_empty = uploads.0.is_empty();
            let received = uploads.receive(connection, part, Instant::now())?;
            (received, was_empty && !uploads.0.is_empty())
        };
        if arm_deadline {
            // Later parts only move an existing deadline forward. The accept
            // loop can discover that change when its scheduled deadline fires.
            crate::daemon::wake();
        }
        Ok(match received.checked()? {
            Received::Part(received) => crate::device_service::Reply::ImageStaging {
                received,
                attachment: None,
            },
            Received::Image {
                bytes,
                name,
                max_bytes,
                ..
            } => crate::device_service::Reply::ImageStaging {
                received: bytes.len() as u64,
                attachment: Some(stage(&bytes, &name, max_bytes)?),
            },
        })
    }

    /// Releases abandoned image buffers and returns the next deadline, if any.
    pub fn expire_idle(now: Instant) -> Option<Instant> {
        UPLOADS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .and_then(|uploads| uploads.maintain(now))
    }

    /// Drops what an ended connection was sending: its window closed, lost
    /// the device or cancelled the paste.
    pub fn forget_connection(connection: u64) {
        if let Some(uploads) = UPLOADS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            uploads.forget(connection);
        }
    }

    /// Stages a whole image in this device's own store.
    pub(super) fn stage(
        bytes: &[u8],
        name: &str,
        max_bytes: u64,
    ) -> Result<crate::chat::Attachment, String> {
        let extension = match image::guess_format(bytes) {
            Ok(image::ImageFormat::Png) => "png",
            Ok(image::ImageFormat::Jpeg) => "jpg",
            Ok(image::ImageFormat::Gif) => "gif",
            Ok(image::ImageFormat::WebP) => "webp",
            _ => {
                return Err(
                    "The device received a file that isn't a PNG, JPEG, GIF or WebP image.".into(),
                );
            }
        };
        crate::chat::attachment_assets::stage_validated(bytes, name, extension, max_bytes)
    }

    impl Uploads {
        fn expire_idle(&mut self, now: Instant) {
            self.0
                .retain(|_, upload| now.saturating_duration_since(upload.touched) < IDLE);
        }

        pub(super) fn maintain(&mut self, now: Instant) -> Option<Instant> {
            self.expire_idle(now);
            self.0.values().map(|upload| upload.touched + IDLE).min()
        }

        pub(super) fn forget(&mut self, connection: u64) {
            self.0.retain(|(owner, _), _| *owner != connection);
        }

        pub(super) fn receive(
            &mut self,
            connection: u64,
            part: ImagePart,
            now: Instant,
        ) -> Result<Received, String> {
            self.expire_idle(now);
            let key = (connection, part.upload);
            // Whatever the provider takes inline, its driver sends a larger
            // image by its path; only the image store bounds what is kept.
            let max_bytes = MAX_IMAGE_BYTES;
            if part.total == 0 || part.total > max_bytes {
                self.0.remove(&key);
                return Err(format!(
                    "The device keeps images of up to {} MiB.",
                    max_bytes / (1024 * 1024)
                ));
            }
            let end = part.offset.checked_add(part.bytes.len() as u64);
            if part.bytes.is_empty()
                || part.bytes.len() > PART_BYTES
                || end.is_none_or(|end| end > part.total)
                || part.name.len() > super::MAX_NAME_BYTES
                || part.sha256.len() != 64
                || !part
                    .sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
            {
                self.0.remove(&key);
                return Err(
                    "The device couldn't read the image it was sent. Attach the image again."
                        .into(),
                );
            }
            if part.offset == 0 {
                // A whole image in one part needs nothing held between parts.
                if part.bytes.len() as u64 == part.total {
                    self.0.remove(&key);
                    return Ok(Received::Image {
                        bytes: part.bytes,
                        name: part.name,
                        sha256: part.sha256,
                        max_bytes,
                    });
                }
                let buffered = self
                    .0
                    .iter()
                    .filter(|(id, _)| **id != key)
                    .map(|(_, upload)| upload.total)
                    .sum::<u64>();
                if self.0.len() >= MAX_UPLOADS
                    || buffered.saturating_add(part.total) > MAX_BUFFERED_BYTES
                {
                    return Err("The device is already receiving other images. Wait for them to finish, then attach this one again.".into());
                }
                // The budget reserves the whole image; memory grows only as
                // its parts arrive.
                let bytes = part.bytes;
                let received = bytes.len() as u64;
                self.0.insert(
                    key,
                    Upload {
                        provider: part.provider,
                        name: part.name,
                        total: part.total,
                        sha256: part.sha256,
                        bytes,
                        touched: now,
                    },
                );
                return Ok(Received::Part(received));
            }
            let Some(upload) = self.0.get_mut(&key) else {
                return Err(INTERRUPTED.into());
            };
            if upload.provider != part.provider
                || upload.name != part.name
                || upload.total != part.total
                || upload.sha256 != part.sha256
                || upload.bytes.len() as u64 != part.offset
            {
                self.0.remove(&key);
                return Err(INTERRUPTED.into());
            }
            // Grow as a vector would, by doubling, but never past the image.
            let needed = upload.bytes.len() + part.bytes.len();
            if upload.bytes.capacity() < needed {
                let wanted = (upload.bytes.capacity() * 2).clamp(needed, upload.total as usize);
                upload.bytes.reserve_exact(wanted - upload.bytes.len());
            }
            upload.bytes.extend_from_slice(&part.bytes);
            upload.touched = now;
            if (upload.bytes.len() as u64) < upload.total {
                return Ok(Received::Part(upload.bytes.len() as u64));
            }
            let upload = self.0.remove(&key).expect("the upload was just found");
            Ok(Received::Image {
                bytes: upload.bytes,
                name: upload.name,
                sha256: upload.sha256,
                max_bytes,
            })
        }

        #[cfg(test)]
        pub(super) fn held(&self) -> usize {
            self.0.len()
        }

        #[cfg(test)]
        pub(super) fn capacity(&self) -> usize {
            self.0.values().map(|upload| upload.bytes.capacity()).sum()
        }
    }
}

/// Why an image did not reach the device, in words for the person sending it.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendError {
    /// The device or this computer turned the image down.
    Refused(String),
    /// The device could not be asked.
    Failed(String),
    /// The device could not be reached, or stopped answering.
    Lost(String),
}

/// The most bytes a person's attachment sends in one part. Smaller than
/// [`PART_BYTES`], which a device accepts, so that progress moves and a
/// stall shows within [`TRANSFER_STALL`] even over a slow link.
pub const TRANSFER_PART_BYTES: usize = 256 * 1024;

/// How long a transfer to a device waits for it to take one part, or for a
/// connection to it to open, before it calls the device unreachable. A part
/// of [`TRANSFER_PART_BYTES`] needs about 9 KB/s to arrive in time.
pub const TRANSFER_STALL: std::time::Duration = std::time::Duration::from_secs(30);

/// Sends a validated image to the selected device in parts, and answers the
/// attachment the device staged. `sent` hears how many bytes the device holds
/// after each part, and stops the transfer by returning an error.
/// `cancellation` ends a part the device is slow to take as soon as it is
/// cancelled.
#[cfg(feature = "ui")]
pub fn send(
    bytes: &[u8],
    name: &str,
    provider: crate::agent::Provider,
    sent: impl FnMut(u64) -> Result<(), String>,
    cancellation: &crate::device_service::file_upload::Cancellation,
) -> Result<crate::chat::Attachment, SendError> {
    let device = crate::device::selected().map_or("the device", |device| device.name.as_str());
    // Every part goes over one connection, so the device knows the transfer
    // ended, and drops what it holds of it, once that connection closes.
    let mut client = connect_for_transfer(device, failure_message)?;
    let _connection = cancellation.register(&client)?;
    send_with(bytes, name, provider, device, sent, |operation| {
        client
            .device_operation_until(operation, std::time::Instant::now() + TRANSFER_STALL)
            .map_err(|error| part_failure(error, device, "image", failure_message))
    })
}

/// A connection to the selected device for an attachment a person is
/// sending. It is the connection of an explicit action: it dials the device
/// even where a record of an earlier, unattended attempt says it was down,
/// and it opens within the remote handshake budget or fails.
#[cfg(feature = "ui")]
pub(super) fn connect_for_transfer(
    device: &str,
    refused: impl FnOnce(crate::device_service::Failure, &str) -> SendError,
) -> Result<crate::control::ControlClient, SendError> {
    crate::device_service::connect_described(
        crate::agent_execution::Authority::from_environment(),
        crate::control::daemon_autostart_disabled(),
        || {
            crate::device::registry()
                .primary()
                .socket_path_for_explicit_action()
                .map_err(|error| error.to_string())
        },
        crate::device_service::ready_client_for_explicit_action,
        Unopened::from,
    )
    .map_err(|unopened| unopened.message(device, refused))
}

/// Why no connection for a transfer opened.
#[cfg(feature = "ui")]
pub(super) struct Unopened {
    failure: crate::device_service::Failure,
    /// The device gave no answer, rather than another computer, this one or
    /// the device itself refusing.
    lost: bool,
}

#[cfg(feature = "ui")]
impl From<crate::control::ControlError> for Unopened {
    fn from(error: crate::control::ControlError) -> Self {
        Self {
            lost: crate::device_service::gave_no_answer(&error),
            failure: failure(error),
        }
    }
}

#[cfg(feature = "ui")]
impl From<String> for Unopened {
    fn from(message: String) -> Self {
        Self {
            lost: false,
            failure: message.into(),
        }
    }
}

#[cfg(feature = "ui")]
impl Unopened {
    /// What a person reads: `refused` words every failure but the device not
    /// being reached.
    pub(super) fn message(
        self,
        device: &str,
        refused: impl FnOnce(crate::device_service::Failure, &str) -> SendError,
    ) -> SendError {
        match self.failure {
            crate::device_service::Failure::Failed(detail) if self.lost => {
                unreachable(device, &detail)
            }
            failure => refused(failure, device),
        }
    }
}

/// What a person reads when the device could not be reached at all.
#[cfg(feature = "ui")]
fn unreachable(device: &str, detail: &str) -> SendError {
    let detail = crate::device::newest_stream_diagnostic().unwrap_or_else(|| detail.to_owned());
    SendError::Lost(format!(
        "Can't reach {device} ({}).",
        detail.trim_end_matches('.')
    ))
}

/// What a part's failure says: a device that stopped taking parts, or a
/// connection that ended, says so plainly; anything else as `other` words
/// the device's or the client's failure.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
pub(super) fn part_failure(
    error: crate::control::ControlError,
    device: &str,
    noun: &str,
    other: impl FnOnce(crate::device_service::Failure, &str) -> SendError,
) -> SendError {
    use crate::control::ControlError;
    if crate::control::is_timeout_error(&error) {
        return SendError::Lost(format!(
            "{device} stopped responding while the {noun} was sent."
        ));
    }
    match error {
        ControlError::ConnectionRejected { .. } => SendError::Failed(format!(
            "The connection to {device} ended while the {noun} was sent."
        )),
        ControlError::ConnectionClosed
        | ControlError::Frame(crate::terminal::ipc::FrameError::Io(_)) => SendError::Lost(format!(
            "The connection to {device} ended while the {noun} was sent."
        )),
        error => other(failure(error), device),
    }
}

/// The device words its own refusals for the person sending; a failure to
/// reach it or to carry the request out keeps the client's framing.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
pub(super) fn failure(error: crate::control::ControlError) -> crate::device_service::Failure {
    use crate::{control::ControlError, device_service::Failure, terminal_ipc::ProtocolErrorCode};
    match error {
        ControlError::UnsupportedVersion { actual } => Failure::Incompatible(actual),
        ControlError::DeviceAccess(message)
        | ControlError::Remote {
            code: ProtocolErrorCode::InvalidRequest | ProtocolErrorCode::PermissionDenied,
            message,
            ..
        } => Failure::Refused(message),
        error => Failure::Failed(error.to_string()),
    }
}

#[cfg(any(feature = "ui", all(test, feature = "host")))]
pub(super) fn send_with(
    bytes: &[u8],
    name: &str,
    provider: crate::agent::Provider,
    device: &str,
    mut sent: impl FnMut(u64) -> Result<(), String>,
    mut request: impl FnMut(
        crate::device_service::Operation,
    ) -> Result<crate::device_service::Reply, SendError>,
) -> Result<crate::chat::Attachment, SendError> {
    use crate::digest::sha256_hex;
    let name = within(name, MAX_NAME_BYTES);
    let upload = uuid::Uuid::new_v4();
    let sha256 = sha256_hex(bytes);
    let total = bytes.len() as u64;
    let mut offset = 0usize;
    for chunk in bytes.chunks(TRANSFER_PART_BYTES) {
        let part = ImagePart {
            upload,
            provider,
            name: name.into(),
            total,
            sha256: sha256.clone(),
            offset: offset as u64,
            bytes: chunk.to_vec(),
        };
        offset += chunk.len();
        let reply = request(crate::device_service::Operation::StageImagePart(part))?;
        let crate::device_service::Reply::ImageStaging {
            received,
            attachment,
        } = reply
        else {
            return Err(SendError::Failed(format!(
                "{device} answered the image transfer with something else. Attach the image again."
            )));
        };
        if received != offset as u64 {
            return Err(SendError::Failed(format!(
                "{device} lost part of the image. Attach the image again."
            )));
        }
        sent(received).map_err(SendError::Refused)?;
        if let Some(attachment) = attachment {
            if offset as u64 != total || attachment.reference.is_none() {
                return Err(SendError::Failed(format!(
                    "{device} didn't keep the image it was sent. Attach the image again."
                )));
            }
            return Ok(attachment);
        }
    }
    Err(SendError::Failed(format!(
        "{device} didn't keep the image it was sent. Attach the image again."
    )))
}

#[cfg(any(feature = "ui", all(test, feature = "host")))]
fn failure_message(failure: crate::device_service::Failure, device: &str) -> SendError {
    use crate::device_service::Failure;
    match failure {
        Failure::Refused(message) => SendError::Refused(message),
        Failure::Incompatible(actual) if actual < crate::terminal::ipc::PROTOCOL_VERSION => {
            SendError::Refused(format!(
                "{device} runs an older version of cagents that can't receive images from this window. Update it from the device banner, or run `cagents device update {device}`, then attach the image again."
            ))
        }
        Failure::Incompatible(_) => SendError::Refused(format!(
            "{device} runs a newer version of cagents than this computer. Update cagents here, then attach the image again."
        )),
        Failure::Failed(error) => {
            SendError::Failed(format!("Couldn't send the image to {device}: {error}"))
        }
    }
}

#[cfg(all(test, feature = "host"))]
mod tests {
    use super::{receive::*, *};
    use crate::agent::Provider;
    use crate::digest::sha256_hex;
    use std::time::{Duration, Instant};

    fn digest(bytes: &[u8]) -> String {
        sha256_hex(bytes)
    }

    fn parts(bytes: &[u8], provider: Provider) -> Vec<ImagePart> {
        let upload = uuid::Uuid::new_v4();
        let mut offset = 0;
        bytes
            .chunks(PART_BYTES)
            .map(|chunk| {
                let part = ImagePart {
                    upload,
                    provider,
                    name: "screenshot.png".into(),
                    total: bytes.len() as u64,
                    sha256: digest(bytes),
                    offset,
                    bytes: chunk.to_vec(),
                };
                offset += chunk.len() as u64;
                part
            })
            .collect()
    }

    /// Three and a half parts of bytes that start as a PNG.
    fn large_png() -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.resize(PART_BYTES * 3 + PART_BYTES / 2, 7);
        bytes
    }

    #[test]
    fn an_image_arrives_whole_across_parts_and_is_held_no_longer() {
        let bytes = large_png();
        let mut uploads = Uploads::default();
        let now = Instant::now();
        let mut answers = Vec::new();
        for part in parts(&bytes, Provider::Codex) {
            answers.push(
                uploads
                    .receive(1, part, now)
                    .and_then(Received::checked)
                    .unwrap(),
            );
        }
        let last = answers.pop().unwrap();
        assert_eq!(
            answers,
            [1, 2, 3].map(|n| Received::Part((PART_BYTES * n) as u64))
        );
        assert_eq!(
            last,
            Received::Image {
                sha256: digest(&bytes),
                bytes,
                name: "screenshot.png".into(),
                max_bytes: crate::chat::attachment_assets::MAX_IMAGE_BYTES,
            }
        );
        assert_eq!(uploads.held(), 0);
    }

    #[test]
    fn a_part_out_of_order_or_from_another_image_ends_the_transfer() {
        let bytes = large_png();
        let mut uploads = Uploads::default();
        let now = Instant::now();
        let mut sent = parts(&bytes, Provider::Codex).into_iter();
        uploads.receive(1, sent.next().unwrap(), now).unwrap();
        let skipped = sent.nth(1).unwrap();
        let error = uploads.receive(1, skipped, now).unwrap_err();
        assert!(error.contains("interrupted"), "{error}");
        assert_eq!(uploads.held(), 0);

        let mut sent = parts(&bytes, Provider::Codex).into_iter();
        uploads.receive(1, sent.next().unwrap(), now).unwrap();
        let mut renamed = sent.next().unwrap();
        renamed.name = "other.png".into();
        assert!(uploads.receive(1, renamed, now).is_err());
        assert_eq!(uploads.held(), 0);
    }

    #[test]
    fn an_abandoned_transfer_is_forgotten_after_its_idle_time() {
        let bytes = large_png();
        let mut uploads = Uploads::default();
        let start = Instant::now();
        let mut sent = parts(&bytes, Provider::Codex).into_iter();
        uploads.receive(1, sent.next().unwrap(), start).unwrap();
        let error = uploads
            .receive(
                1,
                sent.next().unwrap(),
                start + IDLE + Duration::from_secs(1),
            )
            .unwrap_err();
        assert!(error.contains("interrupted"), "{error}");
        assert_eq!(uploads.held(), 0);
    }

    #[test]
    fn the_idle_deadline_releases_buffers_with_the_connection_still_open() {
        let bytes = large_png();
        let mut uploads = Uploads::default();
        let start = Instant::now();
        let mut abandoned = parts(&bytes, Provider::Codex).into_iter();
        let mut active = parts(&bytes, Provider::Codex).into_iter();
        uploads
            .receive(1, abandoned.next().unwrap(), start)
            .unwrap();
        uploads.receive(1, active.next().unwrap(), start).unwrap();
        let refresh = start + IDLE / 2;
        uploads.receive(1, active.next().unwrap(), refresh).unwrap();

        assert_eq!(uploads.maintain(refresh), Some(start + IDLE));
        assert_eq!(uploads.capacity(), 3 * PART_BYTES);
        assert_eq!(uploads.maintain(start + IDLE), Some(refresh + IDLE));
        assert_eq!(uploads.capacity(), 2 * PART_BYTES);
        assert_eq!(uploads.maintain(refresh + IDLE), None);
        assert_eq!(uploads.capacity(), 0);
    }

    #[test]
    fn a_transfer_belongs_to_its_connection_and_ends_with_it() {
        let bytes = large_png();
        let mut uploads = Uploads::default();
        let now = Instant::now();
        let mut sent = parts(&bytes, Provider::Codex).into_iter();
        uploads.receive(1, sent.next().unwrap(), now).unwrap();
        // Another connection can't continue it, and doesn't end it.
        let error = uploads.receive(2, sent.next().unwrap(), now).unwrap_err();
        assert!(error.contains("interrupted"), "{error}");
        assert_eq!(uploads.held(), 1);

        // A cancelled paste's connection closes; its budget is free at once.
        for _ in 0..3 {
            uploads
                .receive(1, parts(&bytes, Provider::Codex).remove(0), now)
                .unwrap();
        }
        uploads.forget(2);
        assert_eq!(uploads.held(), 4);
        uploads.forget(1);
        assert_eq!(uploads.held(), 0);
        uploads
            .receive(3, parts(&bytes, Provider::Codex).remove(0), now)
            .unwrap();
    }

    #[test]
    fn the_buffer_grows_with_its_parts_and_never_past_its_image() {
        let bytes = large_png();
        let mut uploads = Uploads::default();
        let now = Instant::now();
        let mut sent = parts(&bytes, Provider::Codex).into_iter();
        uploads.receive(1, sent.next().unwrap(), now).unwrap();
        assert!(uploads.capacity() <= PART_BYTES);
        uploads.receive(1, sent.next().unwrap(), now).unwrap();
        uploads.receive(1, sent.next().unwrap(), now).unwrap();
        assert!(uploads.capacity() <= bytes.len(), "{}", uploads.capacity());
    }

    #[test]
    fn the_store_size_rule_and_the_upload_budget_bound_what_is_held() {
        let bytes = large_png();
        let now = Instant::now();
        // An image past what Claude takes inline is still kept; its driver
        // sends it by its path.
        let mut larger = parts(&bytes, Provider::Claude).remove(0);
        larger.total = 6 * 1024 * 1024;
        let mut uploads = Uploads::default();
        assert_eq!(
            uploads.receive(1, larger, now),
            Ok(Received::Part(PART_BYTES as u64))
        );
        // Past what the store keeps, it is refused before anything is held.
        let mut uploads = Uploads::default();
        let mut oversized = parts(&bytes, Provider::Claude).remove(0);
        oversized.total = crate::chat::attachment_assets::MAX_IMAGE_BYTES + 1;
        let error = uploads.receive(1, oversized, now).unwrap_err();
        assert!(error.contains("32 MiB"), "{error}");
        assert_eq!(uploads.held(), 0);

        let mut past_end = parts(&bytes, Provider::Codex).remove(0);
        past_end.offset = past_end.total;
        assert!(uploads.receive(1, past_end, now).is_err());

        for _ in 0..4 {
            let first = parts(&bytes, Provider::Codex).remove(0);
            uploads.receive(1, first, now).unwrap();
        }
        let error = uploads
            .receive(1, parts(&bytes, Provider::Codex).remove(0), now)
            .unwrap_err();
        assert!(error.contains("already receiving"), "{error}");
        assert_eq!(uploads.held(), 4);
    }

    #[test]
    fn bytes_that_do_not_match_their_digest_are_not_staged() {
        let bytes = large_png();
        let mut uploads = Uploads::default();
        let now = Instant::now();
        let mut sent = parts(&bytes, Provider::Codex);
        sent.last_mut().unwrap().bytes[0] ^= 1;
        let mut result = Ok(Received::Part(0));
        for part in sent {
            result = uploads.receive(1, part, now).and_then(Received::checked);
        }
        assert!(result.unwrap_err().contains("changed on its way"));
        assert_eq!(uploads.held(), 0);
    }

    #[test]
    fn a_whole_image_is_staged_in_the_devices_own_store() {
        crate::chat::attachment_assets::with_test_image(|existing| {
            let bytes = std::fs::read(&existing.path).unwrap();
            let device = existing.reference.as_ref().unwrap().device;
            let staged = stage(&bytes, "pasted.png", u64::MAX).unwrap();
            let reference = staged.reference.as_ref().unwrap();
            assert_eq!(reference.device, device);
            assert_eq!(reference.extension, "png");
            assert_eq!(reference.sha256, digest(&bytes));
            assert_ne!(reference.id, existing.reference.as_ref().unwrap().id);
            assert_eq!(std::fs::read(&staged.path).unwrap(), bytes);

            let error = stage(b"plain text, not an image", "notes.png", u64::MAX).unwrap_err();
            assert!(error.contains("isn't a PNG"), "{error}");
        });
    }

    #[test]
    fn the_window_sends_every_part_and_takes_the_devices_attachment() {
        crate::chat::attachment_assets::with_test_image(|existing| {
            let mut bytes = std::fs::read(&existing.path).unwrap();
            // Trailing bytes after the image's end keep it a PNG to the device.
            bytes.resize(PART_BYTES * 2 + 10, 0);
            let mut uploads = Uploads::default();
            let mut progress = Vec::new();
            let attachment = send_with(
                &bytes,
                "screenshot.png",
                Provider::Codex,
                "build-host",
                |received| {
                    progress.push(received);
                    Ok(())
                },
                |operation| {
                    let crate::device_service::Operation::StageImagePart(part) = operation else {
                        panic!("only image parts are sent");
                    };
                    assert!(part.bytes.len() <= TRANSFER_PART_BYTES);
                    Ok(
                        match uploads
                            .receive(1, part, Instant::now())
                            .and_then(Received::checked)
                            .unwrap()
                        {
                            Received::Part(received) => {
                                crate::device_service::Reply::ImageStaging {
                                    received,
                                    attachment: None,
                                }
                            }
                            Received::Image {
                                bytes,
                                name,
                                max_bytes,
                                ..
                            } => crate::device_service::Reply::ImageStaging {
                                received: bytes.len() as u64,
                                attachment: Some(stage(&bytes, &name, max_bytes).unwrap()),
                            },
                        },
                    )
                },
            )
            .unwrap();
            // Parts small enough that progress moves, and a stall shows,
            // within the stall budget even over a slow link.
            let parts = bytes.len().div_ceil(TRANSFER_PART_BYTES);
            assert!(parts > 8);
            let expected: Vec<u64> = (1..=parts)
                .map(|part| (part * TRANSFER_PART_BYTES).min(bytes.len()) as u64)
                .collect();
            assert_eq!(progress, expected);
            assert_eq!(std::fs::read(&attachment.path).unwrap(), bytes);
            assert_eq!(attachment.reference.unwrap().name, "screenshot.png");
        });
    }

    #[test]
    fn only_the_devices_own_refusals_reach_the_composer_as_its_words() {
        use crate::{
            control::ControlError, device_service::Failure, terminal_ipc::ProtocolErrorCode,
        };
        let remote = |code| ControlError::Remote {
            code,
            message: "This conversation takes images of up to 5 MiB.".into(),
            retryable: false,
        };
        for code in [
            ProtocolErrorCode::InvalidRequest,
            ProtocolErrorCode::PermissionDenied,
        ] {
            assert!(
                matches!(failure(remote(code)), Failure::Refused(message) if message.contains("5 MiB"))
            );
        }
        // A daemon that is busy or failed did not turn the image down.
        for code in [ProtocolErrorCode::Internal, ProtocolErrorCode::StoreBusy] {
            assert!(matches!(failure(remote(code)), Failure::Failed(_)));
        }
    }

    #[test]
    fn a_long_name_is_cut_where_a_character_ends() {
        let name = format!("{}é.png", "a".repeat(MAX_NAME_BYTES - 1));
        let cut = within(&name, MAX_NAME_BYTES);
        assert_eq!(cut, "a".repeat(MAX_NAME_BYTES - 1));
        assert_eq!(within("short.png", MAX_NAME_BYTES), "short.png");

        let mut sent = None;
        let _ = send_with(
            b"\x89PNG",
            &name,
            Provider::Codex,
            "build-host",
            |_| Ok(()),
            |operation| {
                let crate::device_service::Operation::StageImagePart(part) = operation else {
                    panic!("only image parts are sent");
                };
                sent = Some(part.name);
                Err(SendError::Failed("stop".into()))
            },
        );
        assert_eq!(sent.unwrap().len(), MAX_NAME_BYTES - 1);
    }

    /// A device that stops taking parts, or whose connection ends, is said
    /// to have done so in a sentence of its own; the device's own refusals
    /// keep their words.
    #[test]
    fn a_stalled_or_lost_transfer_says_so_plainly() {
        use crate::{control::ControlError, terminal::ipc::FrameError};
        let words = |failure: crate::device_service::Failure, device: &str| {
            failure_message(failure, device)
        };
        let stalled = part_failure(
            ControlError::ReplyTimeout {
                timeout: TRANSFER_STALL,
                error: FrameError::Io(std::io::ErrorKind::TimedOut.into()),
            },
            "desktop",
            "image",
            words,
        );
        assert_eq!(
            stalled,
            SendError::Lost("desktop stopped responding while the image was sent.".into())
        );
        for lost in [
            ControlError::ConnectionClosed,
            ControlError::Frame(FrameError::Io(std::io::ErrorKind::BrokenPipe.into())),
        ] {
            assert_eq!(
                part_failure(lost, "desktop", "file", words),
                SendError::Lost("The connection to desktop ended while the file was sent.".into())
            );
        }
        let refused = part_failure(
            ControlError::Remote {
                code: crate::terminal_ipc::ProtocolErrorCode::InvalidRequest,
                message: "This conversation takes images of up to 5 MiB.".into(),
                retryable: false,
            },
            "desktop",
            "image",
            words,
        );
        assert_eq!(
            refused,
            SendError::Refused("This conversation takes images of up to 5 MiB.".into())
        );
        // A part waits no longer than the stall budget, and the budget is
        // enough for a part over a slow link.
        assert!(TRANSFER_STALL <= std::time::Duration::from_secs(30));
        assert!(TRANSFER_PART_BYTES as u64 / TRANSFER_STALL.as_secs() <= 10 * 1024);
    }

    #[test]
    fn a_cancelled_or_refused_transfer_stops_and_says_why_plainly() {
        let bytes = large_png();
        let mut requests = 0;
        let error = send_with(
            &bytes,
            "screenshot.png",
            Provider::Codex,
            "build-host",
            |_| Err("Image insertion was cancelled before loading finished.".into()),
            |_| {
                requests += 1;
                Ok(crate::device_service::Reply::ImageStaging {
                    received: TRANSFER_PART_BYTES as u64,
                    attachment: None,
                })
            },
        )
        .unwrap_err();
        assert_eq!(requests, 1);
        assert!(matches!(error, SendError::Refused(message) if message.contains("cancelled")));

        let send = |failure: crate::device_service::Failure| {
            let mut failure = Some(failure);
            send_with(
                &bytes,
                "a.png",
                Provider::Codex,
                "build-host",
                |_| Ok(()),
                |_| {
                    Err(failure_message(
                        failure.take().expect("one part is sent"),
                        "build-host",
                    ))
                },
            )
            .unwrap_err()
        };
        let SendError::Refused(older) = send(crate::device_service::Failure::Incompatible(
            crate::terminal::ipc::PROTOCOL_VERSION - 1,
        )) else {
            panic!("an older device is a refusal");
        };
        assert!(
            older.contains("build-host runs an older version"),
            "{older}"
        );
        assert!(
            older.contains("cagents device update build-host"),
            "{older}"
        );
        let SendError::Refused(newer) = send(crate::device_service::Failure::Incompatible(
            crate::terminal::ipc::PROTOCOL_VERSION + 1,
        )) else {
            panic!("a newer device is a refusal");
        };
        assert!(newer.contains("Update cagents here"), "{newer}");
        assert_eq!(
            send(crate::device_service::Failure::Failed(
                "connection closed".into()
            )),
            SendError::Failed("Couldn't send the image to build-host: connection closed".into())
        );
        assert_eq!(
            send(crate::device_service::Failure::Refused(
                "Image storage is full.".into()
            )),
            SendError::Refused("Image storage is full.".into())
        );
    }
}
