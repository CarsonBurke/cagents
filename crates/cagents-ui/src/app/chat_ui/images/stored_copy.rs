//! An image the app stores itself, such as a conversation's picture or a
//! draft's attachment, opened in another app. Its snapshot path is only a
//! hint, so the app hands on no file it hasn't verified: it reads the bytes
//! through the image's receipt, as the viewer does, checks them against the
//! receipt's digest, and keeps a read-only copy named by that digest in a
//! private folder of this instance's cache, on disk rather than in memory.
//! Opening the same picture again reuses its copy. Copies go once nothing
//! has opened them for [`RETENTION`], and the least recently opened go first
//! once they take more than [`MAX_TOTAL_BYTES`] together.
use super::*;
use std::time::{Duration, SystemTime};

/// The folder of this instance's cache that keeps the copies.
const DIRECTORY: &str = "opened-images";
/// How long a copy is kept after it was last opened: long enough for the
/// app that opened it to have read it, and for the person to open it again.
const RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
/// The most the copies take together.
const MAX_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
/// What a copy being written is called until it is whole.
const PART: &str = ".part";

/// Reads the stored image `reference` names, on the device this window
/// works on when `remote`, and keeps a copy for the system's opener. Blocks;
/// answers the copy's path, or why there is none.
pub(super) fn keep(reference: &chat::ImageReference, remote: bool) -> Result<PathBuf, Failure> {
    let bytes = managed_bytes(reference, remote, crate::device_service::stored_image::read)
        .map_err(Failure::Unreadable)?;
    let directory = crate::instance::project_dirs()
        .ok_or_else(|| Failure::Cache("This computer has no cache folder.".into()))?
        .cache_dir()
        .join(DIRECTORY);
    keep_in(&directory, reference, &bytes, SystemTime::now())
}

/// Why a stored image wasn't kept for another app to open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Its stored copy couldn't be read.
    Unreadable(Unreadable),
    /// It is larger than the most an image may be, in bytes.
    TooLarge(usize),
    /// What was read isn't the image the conversation stored.
    Altered,
    /// What was read is in no format another app is given.
    NotImage,
    /// This computer's cache couldn't keep the copy, as the filesystem said.
    Cache(String),
    /// The copy stopped before it finished, as the runtime said.
    Stopped(String),
}

impl Failure {
    /// Why, in a sentence that doesn't name the image and has no full stop,
    /// to follow a notice that names it.
    pub(in crate::app) fn reason(&self) -> String {
        match self {
            Self::Unreadable(unreadable) => unreadable.reason(),
            Self::TooLarge(limit) => format!(
                "It's larger than the {} MiB an image may be",
                limit.div_ceil(1024 * 1024)
            ),
            Self::Altered => "It doesn't match the image the conversation stored".into(),
            Self::NotImage => "It isn't a PNG, JPEG, GIF or WebP image".into(),
            Self::Cache(_) => "This computer's cache couldn't keep a copy".into(),
            Self::Stopped(_) => "The copy stopped before it finished".into(),
        }
    }
    /// What the person can do about it, as a sentence with no full stop.
    pub(in crate::app) fn recovery(&self) -> Option<&'static str> {
        match self {
            Self::Unreadable(unreadable) => unreadable.recovery(),
            Self::Altered => Some("Attach the image again"),
            _ => None,
        }
    }
    /// What the store, device, filesystem or runtime said, for a notice's
    /// details, when it says more than the reason.
    pub(in crate::app) fn detail(&self) -> Option<&str> {
        match self {
            Self::Unreadable(unreadable) => unreadable.detail(),
            Self::Cache(detail) | Self::Stopped(detail) => Some(detail),
            Self::TooLarge(_) | Self::Altered | Self::NotImage => None,
        }
    }
}

/// Keeps `bytes`, the stored image `reference` names, as a read-only copy
/// in the private folder `directory`, named by their digest with the
/// extension their format has, after checking them against the receipt.
/// A copy already holding them is reused. Then clears copies past
/// [`RETENTION`] or [`MAX_TOTAL_BYTES`], as of `now`.
fn keep_in(
    directory: &Path,
    reference: &chat::ImageReference,
    bytes: &[u8],
    now: SystemTime,
) -> Result<PathBuf, Failure> {
    use sha2::Digest;
    if bytes.len() > MAX_STORED_IMAGE_BYTES {
        return Err(Failure::TooLarge(MAX_STORED_IMAGE_BYTES));
    }
    let digest = base16ct::lower::encode_string(&sha2::Sha256::digest(bytes));
    if digest != reference.sha256 {
        return Err(Failure::Altered);
    }
    let extension = match image::guess_format(bytes) {
        Ok(image::ImageFormat::Png) => "png",
        Ok(image::ImageFormat::Jpeg) => "jpg",
        Ok(image::ImageFormat::Gif) => "gif",
        Ok(image::ImageFormat::WebP) => "webp",
        _ => return Err(Failure::NotImage),
    };
    let storage =
        |error: std::io::Error| Failure::Cache(format!("{}: {error}", directory.display()));
    crate::secure_file::prepare_private_directory(directory).map_err(storage)?;
    let copy = directory.join(format!("{digest}.{extension}"));
    // Opened again: kept as long again as a new copy would be. Refreshed
    // before it is checked, so another open's pruning can't remove a copy
    // this open has just found whole.
    if std::fs::symlink_metadata(&copy).is_ok_and(|metadata| metadata.is_file())
        && let Ok(file) = std::fs::File::open(&copy)
    {
        let _ = file.set_modified(now);
    }
    if !holds(&copy, bytes) {
        write(directory, &copy, bytes, now).map_err(storage)?;
    }
    prune(directory, &copy, bytes.len() as u64, now);
    Ok(copy)
}

/// Whether `copy` is a read-only file of ours holding exactly `bytes`. One
/// the app that opened it replaced, changed or made writable is written
/// again.
fn holds(copy: &Path, bytes: &[u8]) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::symlink_metadata(copy).is_ok_and(|metadata| {
        metadata.is_file()
            && metadata.permissions().mode() & 0o777 == 0o400
            && metadata.len() == bytes.len() as u64
    }) && std::fs::read(copy).is_ok_and(|held| held == bytes)
}

/// Writes `bytes` to a new read-only file beside `copy`, then puts it in
/// `copy`'s place whole, so an app opening `copy` never reads a part.
fn write(directory: &Path, copy: &Path, bytes: &[u8], now: SystemTime) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let part = directory.join(format!(".{}{PART}", uuid::Uuid::new_v4().simple()));
    let written = (|| {
        // Read-only from the start: the app it opens in may not change it.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o400)
            .open(&part)?;
        file.write_all(bytes)?;
        file.set_modified(now)?;
        drop(file);
        std::fs::rename(&part, copy)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    written
}

/// Removes the files in `directory` last opened [`RETENTION`] before `now`,
/// then, from the least recently opened, those beyond the most recently
/// opened that fit in [`MAX_TOTAL_BYTES`] with `kept` of `kept_bytes`. `kept` stays, and so
/// does a copy another open is still writing.
fn prune(directory: &Path, kept: &Path, kept_bytes: u64, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut copies = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        // Not followed: the folder is private, its entries ours.
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if path == kept || !metadata.is_file() {
            continue;
        }
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if now.duration_since(modified).unwrap_or_default() >= RETENTION {
            let _ = std::fs::remove_file(&path);
        } else if !entry.file_name().to_string_lossy().ends_with(PART) {
            copies.push((modified, metadata.len(), path));
        }
    }
    copies.sort_by(|a, b| b.0.cmp(&a.0));
    // Once the cap is reached, every copy opened before goes too.
    let mut total = kept_bytes;
    for (_, bytes, path) in copies {
        total = total.saturating_add(bytes);
        if total > MAX_TOTAL_BYTES {
            let _ = std::fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A reference whose receipt holds `bytes`.
    fn reference(bytes: &[u8]) -> chat::ImageReference {
        use sha2::Digest;
        chat::ImageReference {
            id: uuid::Uuid::new_v4(),
            number: 3,
            device: uuid::Uuid::new_v4(),
            name: "picture.png".into(),
            sha256: base16ct::lower::encode_string(&sha2::Sha256::digest(bytes)),
            extension: "png".into(),
        }
    }

    /// A PNG of one pixel of `shade`, and its reference.
    fn picture(shade: u8) -> (Vec<u8>, chat::ImageReference) {
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            1,
            1,
            image::Rgba([shade, 0, 0, 255]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
        let reference = reference(&bytes);
        (bytes, reference)
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn names(directory: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_copy_is_private_read_only_and_named_by_its_digest_and_format() {
        let cache = tempfile::tempdir().unwrap();
        let directory = cache.path().join(DIRECTORY);
        let (bytes, reference) = picture(1);
        let copy = keep_in(&directory, &reference, &bytes, SystemTime::now()).unwrap();
        assert_eq!(copy, directory.join(format!("{}.png", reference.sha256)));
        assert_eq!(std::fs::read(&copy).unwrap(), bytes);
        assert_eq!(mode(&directory), 0o700, "in a private folder");
        assert_eq!(mode(&copy), 0o400, "read-only and the owner's alone");
        assert_eq!(names(&directory).len(), 1, "no part is left behind");
    }

    #[test]
    fn the_format_comes_from_the_bytes_not_the_receipts_name() {
        let cache = tempfile::tempdir().unwrap();
        let mut jpeg = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::new(2, 2))
            .write_to(
                &mut std::io::Cursor::new(&mut jpeg),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        let reference = reference(&jpeg);
        assert_eq!(reference.extension, "png");
        let copy = keep_in(cache.path(), &reference, &jpeg, SystemTime::now()).unwrap();
        assert_eq!(copy.extension().unwrap(), "jpg");
    }

    #[test]
    fn opening_again_reuses_the_copy_and_restores_one_that_was_changed() {
        let cache = tempfile::tempdir().unwrap();
        let (bytes, reference) = picture(2);
        let start = SystemTime::now();
        let first = keep_in(cache.path(), &reference, &bytes, start).unwrap();
        let later = start + Duration::from_secs(60 * 60);
        let again = keep_in(cache.path(), &reference, &bytes, later).unwrap();
        assert_eq!(first, again);
        assert_eq!(names(cache.path()).len(), 1);
        assert_eq!(
            std::fs::metadata(&again).unwrap().modified().unwrap(),
            later,
            "opening again keeps the copy as long again"
        );
        // An app that saved over the copy doesn't change what opens next.
        std::fs::remove_file(&again).unwrap();
        std::fs::write(&again, b"edited").unwrap();
        let restored = keep_in(cache.path(), &reference, &bytes, later).unwrap();
        assert_eq!(std::fs::read(&restored).unwrap(), bytes);
        assert_eq!(mode(&restored), 0o400);
        // Nor one changed in place with the same length,
        use std::os::unix::fs::PermissionsExt;
        let set_mode = |mode| {
            std::fs::set_permissions(&restored, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        let mut flipped = bytes.clone();
        *flipped.last_mut().unwrap() ^= 1;
        set_mode(0o600);
        std::fs::write(&restored, &flipped).unwrap();
        set_mode(0o400);
        keep_in(cache.path(), &reference, &bytes, later).unwrap();
        assert_eq!(std::fs::read(&restored).unwrap(), bytes);
        // or the same bytes made writable to others.
        set_mode(0o644);
        keep_in(cache.path(), &reference, &bytes, later).unwrap();
        assert_eq!(mode(&restored), 0o400);
        // Nor does a link put in its place.
        std::fs::remove_file(&restored).unwrap();
        let elsewhere = cache.path().join("elsewhere");
        std::fs::write(&elsewhere, &bytes).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &restored).unwrap();
        let relinked = keep_in(cache.path(), &reference, &bytes, later).unwrap();
        assert!(!std::fs::symlink_metadata(&relinked).unwrap().is_symlink());
    }

    #[test]
    fn bytes_that_are_too_large_altered_or_not_an_image_are_refused() {
        let cache = tempfile::tempdir().unwrap();
        let directory = cache.path().join(DIRECTORY);
        let now = SystemTime::now();
        let (bytes, reference) = picture(3);
        let mut altered = bytes.clone();
        *altered.last_mut().unwrap() ^= 1;
        assert_eq!(
            keep_in(&directory, &reference, &altered, now),
            Err(Failure::Altered)
        );
        let text = b"not an image".to_vec();
        assert_eq!(
            keep_in(&directory, &super::tests::reference(&text), &text, now),
            Err(Failure::NotImage)
        );
        let mut oversized = bytes.clone();
        oversized.resize(MAX_STORED_IMAGE_BYTES + 1, 0);
        assert_eq!(
            keep_in(
                &directory,
                &super::tests::reference(&oversized),
                &oversized,
                now
            ),
            Err(Failure::TooLarge(MAX_STORED_IMAGE_BYTES))
        );
        assert!(!directory.exists(), "nothing refused is written");
    }

    #[test]
    fn copies_go_after_their_retention_and_the_oldest_beyond_the_size_cap() {
        let cache = tempfile::tempdir().unwrap();
        let directory = cache.path();
        let now = SystemTime::now();
        let (bytes, reference) = picture(4);
        let aged = |name: &str, len: u64, age: Duration| {
            let path = directory.join(name);
            let file = std::fs::File::create(&path).unwrap();
            file.set_len(len).unwrap();
            file.set_modified(now - age).unwrap();
            path
        };
        let hour = Duration::from_secs(60 * 60);
        let expired = aged("expired.png", 1, RETENTION);
        let stale_part = aged(".stale.part", 1, RETENTION + hour);
        let writing = aged(".writing.part", MAX_TOTAL_BYTES, Duration::ZERO);
        let newest = aged("newest.png", MAX_TOTAL_BYTES / 2, hour);
        let older = aged("older.png", MAX_TOTAL_BYTES / 2, 2 * hour);
        let oldest = aged("oldest.png", 1, 3 * hour);
        let copy = keep_in(directory, &reference, &bytes, now).unwrap();
        assert!(!expired.exists() && !stale_part.exists(), "past retention");
        assert!(writing.exists(), "another open's copy in progress stays");
        assert!(
            copy.exists() && newest.exists(),
            "the most recently opened stay"
        );
        assert!(
            !older.exists() && !oldest.exists(),
            "the least recently opened go beyond the cap"
        );
    }
}
