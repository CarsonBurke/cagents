//! Clipboard image data for the native chat composer.

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use cosmic::iced::clipboard::mime::AllowedMimeTypes;

/// An image offered by the system clipboard. The MIME type decides the file
/// extension; `save` checks the actual bytes before making an attachment.
#[derive(Debug, Clone)]
pub struct Image {
    bytes: std::sync::Arc<[u8]>,
    mime: String,
}

impl Image {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn mime(&self) -> &str {
        &self.mime
    }

    /// Past what the image store keeps: such an image is kept as a file
    /// and attached by its path, which the agent reads with its own tools.
    fn oversized(&self) -> bool {
        self.bytes.len() as u64 > MAX_CLIPBOARD_IMAGE_BYTES
    }
}

impl AllowedMimeTypes for Image {
    fn allowed() -> Cow<'static, [String]> {
        Cow::Owned(
            ["image/png", "image/jpeg", "image/webp", "image/gif"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        )
    }
}

impl TryFrom<(Vec<u8>, String)> for Image {
    type Error = &'static str;

    fn try_from((bytes, mime): (Vec<u8>, String)) -> Result<Self, Self::Error> {
        if !Self::allowed().iter().any(|allowed| allowed == &mime) {
            return Err("Unsupported clipboard image type");
        }
        Ok(Self {
            bytes: bytes.into(),
            mime,
        })
    }
}

/// The largest clipboard image the image store keeps, its own bound. A
/// larger one is kept in the paste cache and attached by its path, and
/// whatever a provider takes inline, its driver sends a larger image by its
/// path.
const MAX_CLIPBOARD_IMAGE_BYTES: u64 = crate::chat::attachment_assets::MAX_IMAGE_BYTES;

/// Why an attachment didn't reach the draft, which the composer says: the input
/// was rejected, took too long, or couldn't be read or saved.
#[derive(Debug, Clone)]
pub enum StagingError {
    Refused(String),
    TimedOut(String),
    Failed(String),
}

impl StagingError {
    fn message(&self) -> &str {
        match self {
            Self::Refused(message) | Self::TimedOut(message) | Self::Failed(message) => message,
        }
    }
}

impl std::fmt::Display for StagingError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

fn storage_error(message: String) -> StagingError {
    if crate::chat::attachment_assets::is_staging_refusal(&message) {
        StagingError::Refused(message)
    } else {
        StagingError::Failed(message)
    }
}

/// What a staging worker reports while it works: in a device window, how
/// many of the image's bytes have reached the device, of how many. It is
/// called while a file is read too, before any have, so that a slow read
/// that goes on isn't taken for a stalled one.
pub type Progress<'a> = &'a mut dyn FnMut(u64, u64);

#[cfg(test)]
fn save(image: Image) -> Result<crate::chat::Attachment, String> {
    save_checked(
        image,
        crate::agent::Provider::Codex,
        &mut |_, _| {},
        || Ok(()),
        &Default::default(),
    )
    .map_err(|error| error.to_string())
}
pub fn save_active(
    image: Image,
    provider: crate::agent::Provider,
    progress: Progress<'_>,
    ticket: &super::attachment_draft::Ticket,
) -> Result<crate::chat::Attachment, StagingError> {
    save_checked(
        image,
        provider,
        progress,
        || ticket.check(),
        ticket.transfer(),
    )
}
fn save_checked(
    image: Image,
    provider: crate::agent::Provider,
    progress: Progress<'_>,
    active: impl Fn() -> Result<(), String>,
    transfer: &crate::device_service::file_upload::Cancellation,
) -> Result<crate::chat::Attachment, StagingError> {
    active().map_err(StagingError::Refused)?;
    if image.oversized() {
        return attach_kept(&image, provider, progress, &active, transfer);
    }
    let extension = checked_extension(&image).map_err(StagingError::Refused)?;
    active().map_err(StagingError::Refused)?;
    publish(
        &image.bytes,
        "Pasted image",
        extension,
        provider,
        progress,
        &active,
        transfer,
    )
}

/// A clipboard image too large for the image store, kept in the paste
/// cache and attached by its path. A device window sends the device a copy
/// and attaches that, and the copy here, only the way there, goes.
fn attach_kept(
    image: &Image,
    provider: crate::agent::Provider,
    progress: Progress<'_>,
    active: &dyn Fn() -> Result<(), String>,
    transfer: &crate::device_service::file_upload::Cancellation,
) -> Result<crate::chat::Attachment, StagingError> {
    let path = keep(image, sniffed_extension(image)).map_err(StagingError::Failed)?;
    if let Err(cancelled) = active() {
        let _ = fs::remove_file(&path);
        return Err(StagingError::Refused(cancelled));
    }
    if !crate::device::is_remote() {
        return Ok(crate::chat::Attachment::file(path));
    }
    let sent = send_file(&path, provider, progress, active, transfer);
    let _ = fs::remove_file(&path);
    sent
}

/// The type of the clipboard's image by its leading bytes, or as the
/// clipboard offered it when they say none. Decoding an image this large
/// only to name it isn't worth its memory: the agent reads the file itself.
fn sniffed_extension(image: &Image) -> &'static str {
    image::guess_format(&image.bytes)
        .ok()
        .and_then(|format| extension(format).ok())
        .or_else(|| offered_format(&image.mime).and_then(|format| extension(format).ok()))
        .unwrap_or("png")
}

fn offered_format(mime: &str) -> Option<image::ImageFormat> {
    match mime {
        "image/png" => Some(image::ImageFormat::Png),
        "image/jpeg" => Some(image::ImageFormat::Jpeg),
        "image/webp" => Some(image::ImageFormat::WebP),
        "image/gif" => Some(image::ImageFormat::Gif),
        _ => None,
    }
}

/// The file extension for a clipboard image whose bytes decode as the type
/// the clipboard offered them as.
fn checked_extension(image: &Image) -> Result<&'static str, String> {
    let expected =
        offered_format(&image.mime).ok_or_else(|| "Unsupported clipboard image type".to_owned())?;
    let actual = super::image_decode::validate_attachment(&image.bytes)?;
    if actual != expected {
        return Err("Clipboard image data does not match its image type.".into());
    }
    extension(actual)
}

/// Keeps a clipboard image as a private file of its own in the paste cache,
/// named for its type, and answers where. The cache keeps it 30 days.
fn keep(image: &Image, extension: &str) -> Result<PathBuf, String> {
    let directory =
        cache_directory().ok_or("This computer has no cache folder to keep a pasted image in.")?;
    crate::secure_file::prepare_private_directory(directory)
        .map_err(|error| format!("Cannot prepare {}: {error}", directory.display()))?;
    prune_cache();
    let path = directory.join(format!("paste-{}.{extension}", uuid::Uuid::new_v4()));
    write_new_private(&path, &image.bytes)
        .map_err(|error| format!("Cannot keep the pasted image: {error}"))?;
    Ok(path)
}

/// Keeps a clipboard image pasted into a terminal where the terminal's shell
/// runs, and answers its path there, for the paste to name: in this
/// computer's paste cache, or in a device window in the device's upload
/// store. Both keep a paste for 30 days, long enough for any prompt that names
/// it to be read.
pub fn stage_for_terminal(
    image: &Image,
    progress: Progress<'_>,
    cancellation: &crate::device_service::file_upload::Cancellation,
) -> Result<PathBuf, String> {
    cancellation.check()?;
    // An image too large to check is named for the type its bytes start as.
    let extension = if image.oversized() {
        sniffed_extension(image)
    } else {
        checked_extension(image)?
    };
    let path = keep(image, extension)?;
    if !crate::device::is_remote() {
        return Ok(path);
    }
    let sent = send_for_terminal(&path, progress, cancellation);
    // The device keeps its own copy, and this one was only the way there.
    let _ = fs::remove_file(&path);
    sent
}

/// Sends a file on this computer to a device window's device for its
/// terminal to read, and answers the path the device keeps it at.
pub fn send_for_terminal(
    path: &Path,
    progress: Progress<'_>,
    cancellation: &crate::device_service::file_upload::Cancellation,
) -> Result<PathBuf, String> {
    crate::device_service::file_upload::send_terminal(path, progress, cancellation).map_err(
        |error| match error {
            crate::device_service::image_upload::SendError::Refused(message)
            | crate::device_service::image_upload::SendError::Failed(message) => message,
        },
    )
}

fn write_new_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    if written.is_err() {
        let _ = fs::remove_file(path);
    }
    written
}

/// Keeps a validated image where its conversation runs: in this computer's
/// image store, or, in a device window, in the device's, sent there over the
/// window's connection.
fn publish(
    bytes: &[u8],
    name: &str,
    extension: &str,
    provider: crate::agent::Provider,
    progress: Progress<'_>,
    active: &dyn Fn() -> Result<(), String>,
    transfer: &crate::device_service::file_upload::Cancellation,
) -> Result<crate::chat::Attachment, StagingError> {
    let total = bytes.len() as u64;
    progress(0, total);
    if !crate::device::is_remote() {
        return crate::chat::attachment_assets::stage_validated_while(
            bytes,
            name,
            extension,
            MAX_CLIPBOARD_IMAGE_BYTES,
            || active().is_ok(),
        )
        .map_err(storage_error);
    }
    crate::device_service::image_upload::send(
        bytes,
        name,
        provider,
        |received| {
            progress(received, total);
            active()
        },
        transfer,
    )
    .map_err(|error| match error {
        // The device words its refusals for the composer, storage it can't
        // write included: the window has nothing more to show of it.
        crate::device_service::image_upload::SendError::Refused(message) => {
            StagingError::Refused(message)
        }
        crate::device_service::image_upload::SendError::Failed(message) => {
            StagingError::Failed(message)
        }
    })
}

fn extension(format: image::ImageFormat) -> Result<&'static str, String> {
    match format {
        image::ImageFormat::Png => Ok("png"),
        image::ImageFormat::Jpeg => Ok("jpg"),
        image::ImageFormat::Gif => Ok("gif"),
        image::ImageFormat::WebP => Ok("webp"),
        _ => Err("Unsupported attachment image type".into()),
    }
}

/// How much of a file is read before saying that its read goes on.
const READ_PART: u64 = 256 * 1024;

/// Reads `source` as [`crate::fs_safety::read_bounded`] does, calling `moved`
/// after each part. Once that says that nobody waits, the rest isn't read.
fn read_in_parts(
    source: &mut impl Read,
    limit: u64,
    mut moved: impl FnMut() -> bool,
) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    loop {
        let left = limit.saturating_add(1).saturating_sub(bytes.len() as u64);
        let part = source
            .by_ref()
            .take(left.min(READ_PART))
            .read_to_end(&mut bytes)?;
        if part == 0 || !moved() {
            return Ok(bytes);
        }
    }
}

/// A user-selected local image is read once, bounded, then validated and
/// copied to immutable device-owned data. Any other file, and an image the
/// store can't keep as one, such as one past its size bound or one that
/// doesn't decode, is attached by its path, which the agent reads with its
/// own tools; a device window sends the device a copy first.
pub fn stage_file_active(
    path: PathBuf,
    provider: crate::agent::Provider,
    progress: Progress<'_>,
    ticket: &super::attachment_draft::Ticket,
) -> Result<crate::chat::Attachment, StagingError> {
    if let Some(image) = stage_image_active(&path, provider, progress, ticket)? {
        return Ok(image);
    }
    if crate::device::is_remote() {
        send_file(
            &path,
            provider,
            progress,
            &|| ticket.check(),
            ticket.transfer(),
        )
    } else {
        Ok(crate::chat::Attachment::file(path))
    }
}

/// The same of an image alone: `None` for any other file, and for an image the
/// store can't keep as one.
pub fn stage_image_active(
    path: &Path,
    provider: crate::agent::Provider,
    progress: Progress<'_>,
    ticket: &super::attachment_draft::Ticket,
) -> Result<Option<crate::chat::Attachment>, StagingError> {
    ticket.check().map_err(StagingError::Refused)?;
    if !crate::chat::is_image_path(path) {
        return Ok(None);
    }
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| StagingError::Failed(format!("Cannot open image {}: {e}", path.display())))?;
    ticket.check().map_err(StagingError::Refused)?;
    let metadata = file
        .metadata()
        .map_err(|e| StagingError::Failed(e.to_string()))?;
    if !metadata.is_file() {
        return Err(StagingError::Refused(
            "Attachment image is not a regular file.".into(),
        ));
    }
    if metadata.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return Ok(None);
    }
    ticket.check().map_err(StagingError::Refused)?;
    let bytes = read_in_parts(&mut file, MAX_CLIPBOARD_IMAGE_BYTES, || {
        progress(0, metadata.len());
        ticket.check().is_ok()
    })
    .map_err(|e| StagingError::Failed(format!("Cannot read image {}: {e}", path.display())))?;
    drop(file);
    ticket.check().map_err(StagingError::Refused)?;
    let actual = match super::image_decode::validate_attachment(&bytes) {
        Ok(actual) => actual,
        Err(busy) if busy == super::image_decode::IMAGE_MEMORY_BUSY => {
            return Err(StagingError::Refused(busy));
        }
        // It grew past the bound since its size was read, or it is no
        // image the store keeps; the agent can still open it.
        Err(_) => return Ok(None),
    };
    let name = path
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy();
    ticket.check().map_err(StagingError::Refused)?;
    publish(
        &bytes,
        &name,
        extension(actual).map_err(StagingError::Refused)?,
        provider,
        progress,
        &|| ticket.check(),
        ticket.transfer(),
    )
    .map(Some)
}

/// A device's provider can't read a file on the computer displaying its
/// window, so a device window sends it a copy, kept in the device's upload
/// store, and attaches that copy by its path there.
fn send_file(
    path: &Path,
    provider: crate::agent::Provider,
    progress: Progress<'_>,
    active: &dyn Fn() -> Result<(), String>,
    transfer: &crate::device_service::file_upload::Cancellation,
) -> Result<crate::chat::Attachment, StagingError> {
    const READING_REPORTS: Duration = Duration::from_secs(1);
    active().map_err(StagingError::Refused)?;
    let total = fs::metadata(path).map_or(0, |metadata| metadata.len());
    progress(0, total);
    let progress = RefCell::new(progress);
    let held = Cell::new(0);
    let reported = Cell::new(Instant::now());
    let report = || {
        reported.set(Instant::now());
        (*progress.borrow_mut())(held.get(), total);
    };
    crate::device_service::file_upload::send(
        path,
        provider,
        |received| {
            held.set(received);
            report();
            active()
        },
        // Reading a large file from a slow disk before its first part goes
        // is no stall either.
        &|| {
            active()?;
            if reported.get().elapsed() >= READING_REPORTS {
                report();
            }
            Ok(())
        },
        transfer,
    )
    .map_err(|error| match error {
        crate::device_service::image_upload::SendError::Refused(message) => {
            StagingError::Refused(message)
        }
        crate::device_service::image_upload::SendError::Failed(message) => {
            StagingError::Failed(message)
        }
    })
}

/// Resolved once: the attachment row asks for every attachment on each redraw.
/// Tests keep their pastes in a folder of their own, never the person's.
fn cache_directory() -> Option<&'static Path> {
    static DIRECTORY: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIRECTORY
        .get_or_init(|| {
            #[cfg(test)]
            return tempfile::Builder::new()
                .prefix("cagents-test-pastes-")
                .tempdir()
                .ok()
                .map(|directory| directory.keep().join("chat-pasted-images"));
            #[cfg(not(test))]
            crate::instance::project_dirs().map(|dirs| dirs.cache_dir().join("chat-pasted-images"))
        })
        .as_deref()
}

pub fn prune_cache() {
    const PRUNE_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
    static LAST_PRUNE: Mutex<Option<Instant>> = Mutex::new(None);
    let Some(directory) = cache_directory().filter(|directory| directory.is_dir()) else {
        return;
    };
    let Ok(mut last_prune) = LAST_PRUNE.lock() else {
        return;
    };
    if last_prune.is_some_and(|last| last.elapsed() < PRUNE_INTERVAL) {
        return;
    }
    prune_old_images(directory);
    *last_prune = Some(Instant::now());
}

pub fn is_pasted(path: &std::path::Path) -> bool {
    path.parent() == cache_directory()
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("paste-"))
}

/// Providers may read paths after a send has returned, including queued
/// prompts. Keep recent images available, then clear old cache files at app
/// startup and on later pastes. Only files created by this feature are touched.
fn prune_old_images(directory: &std::path::Path) {
    const RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("paste-"))
        {
            continue;
        }
        if entry
            .metadata()
            .ok()
            .filter(|metadata| metadata.is_file())
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= RETENTION)
        {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A slow read of a large image says that it goes on, part by part, and
    /// ends early once nobody waits for it.
    #[test]
    fn a_long_read_reports_each_part_and_stops_when_nobody_waits() {
        let source = vec![7u8; READ_PART as usize * 2 + 1];
        let mut parts = 0;
        let read = read_in_parts(&mut source.as_slice(), u64::MAX, || {
            parts += 1;
            true
        });
        assert!(read.unwrap() == source);
        assert_eq!(parts, 3);

        let read = read_in_parts(&mut source.as_slice(), u64::MAX, || false);
        assert_eq!(read.unwrap().len() as u64, READ_PART);

        // One byte past the bound tells a file that is too large.
        let read = read_in_parts(&mut source.as_slice(), READ_PART, || true);
        assert_eq!(read.unwrap().len() as u64, READ_PART + 1);
    }

    #[test]
    fn staging_an_image_here_reports_its_read_and_its_write() {
        let _admission = super::super::attachment_draft::test_admission();
        let (ticket, _lease) = super::super::attachment_draft::admit().unwrap();
        crate::chat::attachment_assets::with_test_image(|existing| {
            let total = std::fs::metadata(&existing.path).unwrap().len();
            let mut reports = Vec::new();
            stage_file_active(
                existing.path,
                crate::agent::Provider::Codex,
                &mut |received, total| reports.push((received, total)),
                &ticket,
            )
            .unwrap();
            assert_eq!(reports, [(0, total); 2]);
        });
    }

    #[test]
    fn cancelled_staging_does_not_read_a_selected_file_or_allocate_a_receipt() {
        let _admission = super::super::attachment_draft::test_admission();
        let (ticket, lease) = super::super::attachment_draft::admit().unwrap();
        drop(lease);
        let error = stage_file_active(
            PathBuf::from("/must-not-read-after-cancellation.png"),
            crate::agent::Provider::Codex,
            &mut |_, _| {},
            &ticket,
        )
        .unwrap_err();
        assert!(error.to_string().contains("cancelled"), "{error}");
    }

    #[test]
    fn cancellation_after_decode_prevents_durable_publication() {
        crate::chat::attachment_assets::with_test_image(|existing| {
            let bytes = std::fs::read(&existing.path).unwrap();
            let image = Image::try_from((bytes, "image/png".into())).unwrap();
            let checks = std::cell::Cell::new(0);
            let error = save_checked(
                image,
                crate::agent::Provider::Codex,
                &mut |_, _| {},
                || {
                    checks.set(checks.get() + 1);
                    if checks.get() == 1 {
                        Ok(())
                    } else {
                        Err("cancelled before publication".into())
                    }
                },
                &Default::default(),
            )
            .unwrap_err();
            assert!(error.to_string().contains("cancelled before publication"));
            assert_eq!(checks.get(), 2);
            assert_eq!(
                crate::chat::attachment_assets::list().unwrap().images.len(),
                1
            );
        });
    }

    #[test]
    fn a_terminal_paste_keeps_a_private_copy_named_for_its_type() {
        crate::chat::attachment_assets::with_test_image(|existing| {
            use std::os::unix::fs::PermissionsExt;
            let bytes = std::fs::read(&existing.path).unwrap();
            let image = Image::try_from((bytes.clone(), "image/png".into())).unwrap();
            let path = stage_for_terminal(&image, &mut |_, _| {}, &Default::default()).unwrap();
            assert!(is_pasted(&path), "{}", path.display());
            assert_eq!(path.extension().and_then(|e| e.to_str()), Some("png"));
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            // A second paste of the same image is a copy of its own.
            let again = stage_for_terminal(&image, &mut |_, _| {}, &Default::default()).unwrap();
            assert_ne!(again, path);
            std::fs::remove_file(path).unwrap();
            std::fs::remove_file(again).unwrap();
        });
        let mislabeled = Image::try_from((b"plain text".to_vec(), "image/png".into())).unwrap();
        assert!(stage_for_terminal(&mislabeled, &mut |_, _| {}, &Default::default()).is_err());
    }

    #[test]
    fn rejects_invalid_clipboard_images() {
        let invalid = Image::try_from((b"plain text".to_vec(), "image/png".into())).unwrap();
        assert!(save(invalid).is_err());
        let truncated =
            Image::try_from((b"\x89PNG\r\n\x1a\n".to_vec(), "image/png".into())).unwrap();
        assert!(save(truncated).is_err());
    }

    #[test]
    fn invalid_clipboard_data_is_a_refusal() {
        let _admission = super::super::attachment_draft::test_admission();
        let (ticket, _lease) = super::super::attachment_draft::admit().unwrap();
        let image = Image::try_from((b"plain text".to_vec(), "image/png".into())).unwrap();
        let error = save_active(
            image,
            crate::agent::Provider::Codex,
            &mut |_, _| {},
            &ticket,
        )
        .unwrap_err();
        assert!(matches!(&error, StagingError::Refused(_)), "{error}");
        assert_eq!(error.message(), "The file is not a supported image.");
    }

    #[test]
    fn a_missing_source_image_is_a_failure() {
        let _admission = super::super::attachment_draft::test_admission();
        let (ticket, _lease) = super::super::attachment_draft::admit().unwrap();
        let path = PathBuf::from(format!(
            "/var/tmp/cagents-missing-image-{}.png",
            uuid::Uuid::new_v4()
        ));
        let error = stage_file_active(
            path.clone(),
            crate::agent::Provider::Codex,
            &mut |_, _| {},
            &ticket,
        )
        .unwrap_err();
        assert!(matches!(&error, StagingError::Failed(_)), "{error}");
        assert!(
            error
                .message()
                .starts_with(&format!("Cannot open image {}:", path.display())),
            "{error}"
        );
    }

    #[test]
    fn storage_capacity_is_a_refusal_but_storage_failures_remain_errors() {
        for message in [
            "Image storage is full (2 GiB or 4096 images). No images were removed. Run cagents chat image-assets list, then explicitly remove an image you no longer need before attaching another.",
            "Image storage metadata is full.",
            "Image numbering is exhausted; no identity was reused.",
            "Image exceeds this provider's image size limit or has an unsupported type.",
        ] {
            let error = storage_error(message.into());
            assert!(matches!(&error, StagingError::Refused(_)), "{error}");
            assert_eq!(error.message(), message);
        }
        for message in [
            "Image storage exceeds its size limit.",
            "Image storage metadata is damaged; no image identity was changed.",
            "Image storage must be private to this account.",
            "Cannot write image storage: permission denied",
        ] {
            let error = storage_error(message.into());
            assert!(matches!(&error, StagingError::Failed(_)), "{error}");
            assert_eq!(error.message(), message);
        }
    }

    /// The large-paste tests each look for their own large file in the
    /// shared paste cache.
    static LARGE_PASTES: Mutex<()> = Mutex::new(());

    /// A clipboard image past what the image store keeps isn't refused: it
    /// is kept, whole, as a private file in the paste cache named for the
    /// type its bytes start as, and attached by that path, for a terminal
    /// as for a chat.
    #[test]
    fn a_clipboard_image_past_the_store_bound_attaches_by_its_path() {
        use std::os::unix::fs::PermissionsExt;
        let _large = LARGE_PASTES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A JPEG's signature, offered as PNG: the bytes name the type.
        let mut bytes = b"\xff\xd8\xff\xe0".to_vec();
        bytes.resize(MAX_CLIPBOARD_IMAGE_BYTES as usize + 1, 0);
        let image = Image::try_from((bytes.clone(), "image/png".into())).unwrap();
        let attachment = save(image.clone()).unwrap();
        assert!(attachment.reference.is_none());
        let path = attachment.path;
        assert!(is_pasted(&path), "{}", path.display());
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("jpg"));
        assert!(std::fs::read(&path).unwrap() == bytes);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::remove_file(&path).unwrap();

        let terminal = stage_for_terminal(&image, &mut |_, _| {}, &Default::default()).unwrap();
        assert!(is_pasted(&terminal), "{}", terminal.display());
        assert_ne!(terminal, path);
        assert_eq!(
            std::fs::metadata(&terminal).unwrap().len(),
            bytes.len() as u64
        );
        std::fs::remove_file(terminal).unwrap();

        // Bytes that name no type keep the type the clipboard offered.
        let mut unnamed = vec![0; MAX_CLIPBOARD_IMAGE_BYTES as usize + 1];
        unnamed[0] = b'x';
        let image = Image::try_from((unnamed, "image/webp".into())).unwrap();
        let path = save(image).unwrap().path;
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("webp"));
        std::fs::remove_file(path).unwrap();
    }

    /// A paste cancelled while its large image was being kept leaves no
    /// file behind.
    #[test]
    fn a_cancelled_large_paste_leaves_no_file() {
        let _large = LARGE_PASTES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let image = Image::try_from((
            vec![0; MAX_CLIPBOARD_IMAGE_BYTES as usize + 1],
            "image/png".into(),
        ))
        .unwrap();
        let checks = std::cell::Cell::new(0);
        let error = save_checked(
            image,
            crate::agent::Provider::Claude,
            &mut |_, _| {},
            || {
                checks.set(checks.get() + 1);
                if checks.get() == 1 {
                    Ok(())
                } else {
                    Err("cancelled while keeping".into())
                }
            },
            &Default::default(),
        )
        .unwrap_err();
        assert!(matches!(&error, StagingError::Refused(_)), "{error}");
        let directory = cache_directory().unwrap();
        let kept = fs::read_dir(directory)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .metadata()
                    .is_ok_and(|metadata| metadata.len() > MAX_CLIPBOARD_IMAGE_BYTES)
            })
            .count();
        assert_eq!(kept, 0, "the kept copy went with the cancelled paste");
    }

    /// Any file, and an image the store can't keep as one, attaches by its
    /// path rather than being turned down.
    #[test]
    fn a_file_or_an_image_the_store_cannot_keep_attaches_by_its_path() {
        let _admission = super::super::attachment_draft::test_admission();
        let (ticket, _lease) = super::super::attachment_draft::admit().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let sheet = directory.path().join("10Gmail121226B (2) (1).xlsx");
        std::fs::write(&sheet, b"PK\x03\x04 not an image").unwrap();
        let large = directory.path().join("scan.png");
        let file = std::fs::File::create(&large).unwrap();
        file.set_len(MAX_CLIPBOARD_IMAGE_BYTES + 1).unwrap();
        let mislabeled = directory.path().join("photo.jpg");
        std::fs::write(&mislabeled, b"plain text").unwrap();
        for path in [sheet, large, mislabeled] {
            let attachment = stage_file_active(
                path.clone(),
                crate::agent::Provider::Claude,
                &mut |_, _| {},
                &ticket,
            )
            .unwrap();
            assert_eq!(attachment, crate::chat::Attachment::file(path));
        }
    }
}
