//! The daemon's copies of shown pages, in one private directory.
//!
//! A page is written to a fresh temporary file, synced, and published under
//! its own name, then its record; a copy without a record is one a later step
//! may remove, and is still counted. Published pages are removed only by an
//! explicit operator request.

use super::kept::{
    is_private_file, open_existing, read_record, record_name, storage_error, validate_private,
};
use super::{Kind, MAX_PAGE_BYTES, Record, Shown, clean_title, page_name};
use crate::digest::sha256_hex;
use crate::fs_safety::{self, Root};
use std::{
    ffi::{OsStr, OsString},
    io::Write,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

/// What all the copies together may hold.
pub const MAX_STORE_BYTES: u64 = 256 * 1024 * 1024;
/// How many copies the store may hold.
pub const MAX_STORE_PAGES: usize = 2048;
const RECORD_VERSION: u32 = 1;
const LOCK: &str = "store.lock";
/// More names than this means something else writes here; refuse rather
/// than read an unbounded directory.
const MAX_ENTRIES: usize = 3 * MAX_STORE_PAGES + 64;

/// A page to keep, as the daemon received it.
pub struct Page<'a> {
    pub title: &'a str,
    pub source: &'a str,
    pub session: Uuid,
    pub bytes: &'a [u8],
}

/// Keeps `page` in the store at `directory`, creating the store if need be.
pub fn save(directory: &Path, page: Page<'_>) -> Result<Shown, String> {
    let size = page.bytes.len() as u64;
    if page.bytes.is_empty() {
        return Err("The page is empty.".into());
    }
    if size > MAX_PAGE_BYTES {
        return Err(format!(
            "The page is {}; a page may be at most {}.",
            super::size_label(size),
            super::size_label(MAX_PAGE_BYTES)
        ));
    }
    let title = clean_title(page.title);
    if title.is_empty() {
        return Err("The page needs a title.".into());
    }
    let store = open(directory)?;
    let _lock = lock(&store)?;
    let (pages, bytes) = usage(&store)?;
    if pages >= MAX_STORE_PAGES || bytes.saturating_add(size) > MAX_STORE_BYTES {
        return Err(format!(
            "Artifact storage is full ({} pages, {}). No page was removed to make room; pages no conversation needs can be deleted from {}.",
            MAX_STORE_PAGES,
            super::size_label(MAX_STORE_BYTES),
            directory.display()
        ));
    }
    let id = Uuid::new_v4();
    let record = Record {
        version: RECORD_VERSION,
        id,
        kind: Kind::Html,
        title: title.clone(),
        session: page.session,
        source: clean_title(page.source),
        bytes: size,
        sha256: sha256_hex(page.bytes),
        created_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            }),
    };
    let record_bytes = serde_json::to_vec_pretty(&record).map_err(storage_error)?;
    let name = page_name(id);
    write_new(&store, &name, page.bytes)?;
    write_new(&store, &record_name(id), &record_bytes)?;
    Ok(Shown {
        id,
        title,
        path: directory.join(name),
        bytes: size,
    })
}

/// The record kept for `id`, for a later reader such as a snapshot.
pub fn record(directory: &Path, id: Uuid) -> Result<Record, String> {
    let store = open_existing(directory)?;
    let _lock = lock(&store)?;
    entries(&store)?;
    read_record(&store, id, validate_private)
}

/// Removes the operator-selected page and record. A retry removes whichever
/// entry remains if the first attempt only removed one.
pub fn remove(directory: &Path, id: Uuid) -> Result<bool, String> {
    match std::fs::symlink_metadata(directory) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(storage_error(error)),
    }
    let store = open_existing(directory)?;
    let _lock = lock(&store)?;
    // A targeted removal can free space even if the directory is too large
    // to scan.
    let page_removed = unlink_if_present(&store, OsStr::new(&page_name(id)))?;
    fs_safety::sync_directory(&store).map_err(storage_error)?;
    let record_removed = unlink_if_present(&store, OsStr::new(&record_name(id)))?;
    fs_safety::sync_directory(&store).map_err(storage_error)?;
    Ok(page_removed || record_removed)
}

fn open(directory: &Path) -> Result<Root, String> {
    crate::secure_file::prepare_private_directory(directory).map_err(storage_error)?;
    open_existing(directory)
}

fn lock(store: &Root) -> Result<crate::instance::OwnedLock, String> {
    let file =
        fs_safety::open_or_create_within(store, OsStr::new(LOCK), 0o600).map_err(storage_error)?;
    validate_private(&file)?;
    crate::instance::owned_file_lock(file, libc::LOCK_EX).map_err(storage_error)
}

/// The caller holds the store lock, so no writer still owns a temporary
/// file. Use the exact name format of `fs_safety::create_temporary_in`.
fn entries(store: &Root) -> Result<Vec<OsString>, String> {
    let names = fs_safety::directory_entries_beneath(store, Path::new(""), MAX_ENTRIES)
        .map_err(storage_error)?;
    let mut swept = false;
    for name in names
        .iter()
        .filter(|name| fs_safety::is_temporary_name(name))
    {
        let metadata = match fs_safety::metadata_beneath(store, Path::new(name)) {
            Ok(metadata) => metadata,
            Err(error) if error.is_not_found() => continue,
            Err(error) => return Err(storage_error(error)),
        };
        if !is_private_file(&metadata) {
            continue;
        }
        swept |= unlink_if_present(store, name)?;
    }
    if swept {
        fs_safety::sync_directory(store).map_err(storage_error)?;
    }
    Ok(names)
}

fn unlink_if_present(store: &Root, name: &OsStr) -> Result<bool, String> {
    match fs_safety::unlink_within(store, name) {
        Ok(()) => Ok(true),
        Err(error) if error.is_not_found() => Ok(false),
        Err(error) => Err(storage_error(error)),
    }
}

/// How many pages the store holds, and their bytes.
fn usage(store: &Root) -> Result<(usize, u64), String> {
    let mut pages = 0;
    let mut bytes = 0u64;
    for name in entries(store)? {
        let Some(id) = Path::new(&name)
            .file_stem()
            .and_then(OsStr::to_str)
            .and_then(|stem| stem.parse::<Uuid>().ok())
        else {
            continue;
        };
        if name != OsStr::new(&page_name(id)) {
            continue;
        }
        let metadata =
            fs_safety::metadata_beneath(store, Path::new(&name)).map_err(storage_error)?;
        pages += 1;
        bytes = bytes.saturating_add(metadata.len());
    }
    Ok((pages, bytes))
}

fn write_new(store: &Root, name: &str, bytes: &[u8]) -> Result<(), String> {
    let (mut file, temporary) =
        fs_safety::create_temporary_in(store, 0o600).map_err(storage_error)?;
    let result = (|| {
        file.write_all(bytes).map_err(storage_error)?;
        file.sync_all().map_err(storage_error)?;
        fs_safety::rename_new_within(store, &temporary, OsStr::new(name)).map_err(storage_error)?;
        fs_safety::sync_directory(store).map_err(storage_error)
    })();
    if result.is_err() {
        let _ = fs_safety::unlink_within(store, &temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::super::kept;
    use super::*;
    use crate::digest::sha256_hex;
    use std::os::unix::fs::PermissionsExt;

    fn page<'a>(bytes: &'a [u8]) -> Page<'a> {
        Page {
            title: " Bytes\nsaved ",
            source: "report.html",
            session: Uuid::from_u128(9),
            bytes,
        }
    }

    #[test]
    fn a_page_is_kept_unchanged_and_private_beside_its_record() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("artifacts");
        let body = b"<title>x</title><script>alert(1)</script>\0\xff";
        let shown = save(&directory, page(body)).unwrap();
        assert_eq!(shown.title, "Bytes saved");
        assert_eq!(shown.path, directory.join(page_name(shown.id)));
        assert!(super::super::is_page_path(&shown.path, shown.id));
        assert_eq!(std::fs::read(&shown.path).unwrap(), body);
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&directory), 0o700);
        assert_eq!(mode(&shown.path), 0o600);
        let record = record(&directory, shown.id).unwrap();
        assert_eq!(
            (record.version, record.kind, record.session, record.bytes),
            (1, Kind::Html, Uuid::from_u128(9), body.len() as u64)
        );
        assert_eq!(record.sha256, sha256_hex(body));
        // A second page is a second copy; the first stays.
        let again = save(&directory, page(b"<p>two</p>")).unwrap();
        assert_ne!(again.id, shown.id);
        assert_eq!(std::fs::read(&shown.path).unwrap(), body);
    }

    #[test]
    fn a_page_read_from_another_computer_is_held_to_its_record() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("artifacts");
        let shown = save(&directory, page(b"<p>one</p>")).unwrap();
        let record = std::fs::read(directory.join(record_name(shown.id))).unwrap();
        let parsed = kept::parse_record(&record, shown.id).unwrap();
        let whole = kept::matching(parsed.clone(), b"<p>one</p>".to_vec()).unwrap();
        assert_eq!(whole.bytes, b"<p>one</p>");
        assert_eq!(
            kept::matching(parsed, b"<p>two</p>".to_vec()).unwrap_err(),
            "The page's saved copy changed after it was shown."
        );
        assert_eq!(
            kept::parse_record(&record, Uuid::from_u128(1)).unwrap_err(),
            "The page's record doesn't describe it."
        );
        assert_eq!(
            kept::parse_record(b"{", shown.id).unwrap_err(),
            "The page's record is damaged."
        );
    }

    #[test]
    fn removing_a_page_leaves_other_pages() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("artifacts");
        assert!(!remove(&directory, Uuid::new_v4()).unwrap());
        assert!(!directory.exists());
        let first = save(&directory, page(b"<p>one</p>")).unwrap();
        let second = save(&directory, page(b"<p>two</p>")).unwrap();
        // Finish removing an ID whose HTML is already gone.
        std::fs::remove_file(&first.path).unwrap();
        assert!(remove(&directory, first.id).unwrap());
        assert!(!directory.join(record_name(first.id)).exists());
        assert!(!remove(&directory, first.id).unwrap());
        assert_eq!(std::fs::read(&second.path).unwrap(), b"<p>two</p>");

        assert!(remove(&directory, second.id).unwrap());
        assert!(!second.path.exists());
        assert!(!directory.join(record_name(second.id)).exists());
    }

    #[test]
    fn saving_a_page_sweeps_only_private_store_temporary_files() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("artifacts");
        let kept = save(&directory, page(b"kept")).unwrap();
        let store = open_existing(&directory).unwrap();
        let (temporary, name) = fs_safety::create_temporary_in(&store, 0o600).unwrap();
        drop(temporary);
        let unrelated = directory.join(".cagents-tmp-not-a-store-file");
        std::fs::write(&unrelated, b"leave me").unwrap();
        let outside = root.path().join("outside");
        std::fs::write(&outside, b"outside").unwrap();
        let link = directory.join(".cagents-tmp-00000000000000000000000000000000");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        save(&directory, page(b"another page")).unwrap();
        assert!(!directory.join(name).exists());
        assert_eq!(std::fs::read(&kept.path).unwrap(), b"kept");
        assert!(unrelated.exists());
        assert!(link.is_symlink());
        assert_eq!(std::fs::read(outside).unwrap(), b"outside");
    }

    #[test]
    fn a_record_with_fields_added_later_still_reads() {
        let mut value = serde_json::to_value(Record {
            version: 1,
            id: Uuid::from_u128(1),
            kind: Kind::Html,
            title: "t".into(),
            session: Uuid::from_u128(2),
            source: "s.html".into(),
            bytes: 1,
            sha256: "ab".into(),
            created_ms: 3,
        })
        .unwrap();
        value["snapshot"] = serde_json::json!({ "width": 800 });
        assert!(serde_json::from_value::<Record>(value).is_ok());
    }

    #[test]
    fn empty_oversized_and_untitled_pages_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("artifacts");
        assert!(save(&directory, page(b"")).unwrap_err().contains("empty"));
        let large = vec![b'a'; MAX_PAGE_BYTES as usize + 1];
        assert!(
            save(&directory, page(&large))
                .unwrap_err()
                .contains("at most 1 MB")
        );
        let untitled = Page {
            title: " \n ",
            ..page(b"x")
        };
        assert!(save(&directory, untitled).unwrap_err().contains("title"));
        assert!(save(&directory, page(&large[..MAX_PAGE_BYTES as usize])).is_ok());
    }

    #[test]
    fn a_full_store_refuses_without_removing_anything() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("artifacts");
        let first = save(&directory, page(b"first")).unwrap();
        // Stand-in pages that fill the store's bytes.
        let filler = directory.join(page_name(Uuid::from_u128(1)));
        let file = std::fs::File::create(&filler).unwrap();
        file.set_len(MAX_STORE_BYTES - 5).unwrap();
        assert!(
            save(&directory, page(b"x"))
                .unwrap_err()
                .contains("Artifact storage is full")
        );
        assert!(first.path.exists() && filler.exists());
    }

    #[test]
    fn a_linked_store_is_refused_and_a_shared_one_made_private() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        save(&real, page(b"x")).unwrap();
        assert_eq!(
            std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let linked = root.path().join("linked");
        std::os::unix::fs::symlink(&real, &linked).unwrap();
        assert!(save(&linked, page(b"x")).is_err());
    }

    #[test]
    fn a_kept_page_reads_back_only_as_it_was_kept() {
        let directory = tempfile::tempdir().unwrap();
        let directory = directory.path().join("artifacts");
        let body = b"<title>Chart</title><p>bytes</p>";
        let shown = save(&directory, page(body)).unwrap();
        let read = kept::page(&directory, shown.id).unwrap();
        assert_eq!(read.bytes, body);
        assert_eq!(read.record.id, shown.id);

        assert!(
            kept::page(&directory, Uuid::from_u128(1)).is_err(),
            "no such page"
        );

        // A copy changed after it was kept is refused, though its record
        // still reads.
        let path = directory.join(page_name(shown.id));
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o600);
        std::fs::write(&path, b"<p>something else</p>").unwrap();
        std::fs::set_permissions(&path, permissions).unwrap();
        assert_eq!(
            kept::page(&directory, shown.id).unwrap_err(),
            "The page's saved copy changed after it was shown."
        );
        assert!(record(&directory, shown.id).is_ok());
        assert_eq!(
            kept::shown_page(&directory, &shown).unwrap_err(),
            kept::NotKept::Unreadable("The page's saved copy changed after it was shown.".into())
        );
    }

    /// A page restored from a backup, hard-linked, or reached through a moved
    /// data directory still opens from its card while its bytes are the ones
    /// kept; every other reader still wants the store as it was written.
    #[test]
    fn a_card_opens_a_page_whose_store_is_no_longer_private() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let directory = data.join("artifacts");
        let body = b"<p>kept</p>";
        let shown = save(&directory, page(body)).unwrap();
        let opens = |directory: &Path| {
            assert_eq!(kept::shown_page(directory, &shown).unwrap().bytes, body);
            assert!(kept::page(directory, shown.id).is_err());
            assert!(record(directory, shown.id).is_err());
        };
        let set_mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let record_path = directory.join(record_name(shown.id));

        let moved = root.path().join("moved");
        std::os::unix::fs::symlink(&data, &moved).unwrap();
        opens(&moved.join("artifacts"));

        set_mode(&directory, 0o755);
        opens(&directory);
        set_mode(&directory, 0o700);

        for path in [&shown.path, &record_path] {
            set_mode(path, 0o644);
        }
        opens(&directory);
        for path in [&shown.path, &record_path] {
            set_mode(path, 0o600);
            std::fs::hard_link(path, root.path().join(path.file_name().unwrap())).unwrap();
        }
        opens(&directory);

        // Others who can write there could replace the page once it is checked.
        for (path, mode) in [(&directory, 0o700), (&shown.path, 0o600)] {
            set_mode(path, 0o777);
            assert!(matches!(
                kept::shown_page(&directory, &shown),
                Err(kept::NotKept::Unreadable(_))
            ));
            set_mode(path, mode);
        }

        // The bytes still have to be the ones kept.
        std::fs::write(&shown.path, b"<p>else</p>").unwrap();
        assert!(matches!(
            kept::shown_page(&directory, &shown),
            Err(kept::NotKept::Unreadable(_))
        ));
        std::fs::remove_file(&shown.path).unwrap();
        assert_eq!(
            kept::shown_page(&directory, &shown).unwrap_err(),
            kept::NotKept::Gone
        );
    }

    /// A card's ID, title and size are what a command printed, so an ID
    /// alone opens nothing: the page kept under it must be the card's.
    #[test]
    fn a_card_reads_back_only_the_page_it_names() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("artifacts");
        // Sizes a label keeps, rounds within its unit, and rounds to 1 MB.
        for size in [840, 24 * 1024 + 1, MAX_PAGE_BYTES as usize - 1] {
            let body = vec![b'a'; size];
            let shown = save(&directory, page(&body)).unwrap();
            let card = super::super::read_shown(&super::super::shown_lines(&shown)).unwrap();
            for shown in [&shown, &card] {
                let kept = kept::shown_page(&directory, shown).unwrap();
                assert_eq!(kept.record.id, shown.id);
                assert_eq!(kept.bytes, body, "{size} bytes");
            }
        }

        let mine = save(&directory, page(b"<p>mine</p>")).unwrap();
        let other = save(
            &directory,
            Page {
                title: "Another page",
                ..page(b"<p>other page</p>")
            },
        )
        .unwrap();
        for named in [
            // Another page's ID under this card's title and size.
            Shown {
                id: other.id,
                ..mine.clone()
            },
            // The right title over a page of another size.
            Shown {
                bytes: mine.bytes + 1,
                ..mine.clone()
            },
        ] {
            assert_eq!(
                kept::shown_page(&directory, &named).unwrap_err(),
                kept::NotKept::Another
            );
        }
    }
}
