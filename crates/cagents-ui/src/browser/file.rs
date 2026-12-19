//! Files a browser pane received: downloads Chromium wrote and agent PDFs
//! fetched by the browser host.
//!
//! Each lives in a private directory of its own under the browser cache,
//! which holds a shared lock while anything uses it, so the cache's
//! maintenance removes it only once it is unused and old. Saving puts it in
//! the person's Downloads folder; opening hands it to the desktop.

use std::{
    fs::{self, File, Permissions},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

use crate::browser_cache::private_directory;

/// The longest file name the browser writes, in bytes; most file systems
/// allow 255.
const MAX_FILE_NAME: usize = 200;

/// How far into a file a PDF's signature may start.
const PDF_SIGNATURE_WINDOW: u16 = 1024;

/// A file a pane received.
#[derive(Debug, Clone)]
pub struct ReceivedFile {
    pub path: PathBuf,
    pub bytes: u64,
    /// Whether the file starts like a PDF, whatever its server called it.
    pub is_pdf: bool,
    cache: Option<Arc<CachedDownload>>,
}

/// Holds the cache lock through removal or expiry renewal.
#[derive(Debug)]
struct CacheDirectory {
    tempdir: Option<tempfile::TempDir>,
    lock: File,
    handed_out: AtomicBool,
}

impl CacheDirectory {
    fn create(cache: &Path) -> io::Result<Self> {
        if let Some(parent) = cache.parent() {
            fs::create_dir_all(parent)?;
        }
        match fs::DirBuilder::new().mode(0o700).create(cache) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        private_directory(cache)?;
        let tempdir = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(cache)?;
        let lock = File::open(tempdir.path())?;
        lock.lock_shared()?;
        Ok(Self {
            tempdir: Some(tempdir),
            lock,
            handed_out: AtomicBool::new(false),
        })
    }

    fn path(&self) -> &Path {
        self.tempdir
            .as_ref()
            .expect("cache directory path is only read before drop")
            .path()
    }
}

impl Drop for CacheDirectory {
    fn drop(&mut self) {
        // The desktop may outlive us. Renew before releasing the lock even
        // when runtime shutdown cancels the queued cleanup.
        if *self.handed_out.get_mut() {
            if let Some(tempdir) = self.tempdir.as_mut() {
                tempdir.disable_cleanup(true);
            }
            let _ = self.lock.set_modified(SystemTime::now());
        } else {
            // Remove the directory while still holding the shared lock.
            drop(self.tempdir.take());
        }
        // Release the flock explicitly rather than waiting for the last fd
        // close: a concurrent fork() in this process duplicates the open file
        // description until execve() closes O_CLOEXEC fds, which would keep
        // the shared lock held after `self.lock` drops.
        let _ = self.lock.unlock();
    }
}

/// A cache directory is shared by the preview and any outstanding work.
#[derive(Debug)]
struct CachedDownload {
    directory: Option<CacheDirectory>,
    runtime: tokio::runtime::Handle,
}

impl CachedDownload {
    /// Must run on the runtime that removes the directory once unused.
    fn new(directory: CacheDirectory) -> Arc<Self> {
        Arc::new(Self {
            directory: Some(directory),
            runtime: tokio::runtime::Handle::current(),
        })
    }

    fn handed_out(&self) -> bool {
        self.directory
            .as_ref()
            .is_some_and(|directory| directory.handed_out.load(Ordering::Relaxed))
    }
}

impl Drop for CachedDownload {
    fn drop(&mut self) {
        if let Some(directory) = self.directory.take() {
            // Unlinking a large file can block the UI.
            self.runtime.spawn_blocking(move || drop(directory));
        }
    }
}

impl ReceivedFile {
    /// Whether it lives in the browser cache rather than where the person
    /// keeps it.
    pub fn is_cached(&self) -> bool {
        self.cache.is_some()
    }

    pub fn file_name(&self) -> String {
        self.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    pub fn begin_external_open(self) -> ExternalOpen {
        ExternalOpen {
            file: self,
            may_have_opened: true,
        }
    }

    /// Release this consumer's cache lease after saving when the preview
    /// can use the user's saved copy.
    pub fn use_saved_copy(&mut self, path: &Path) {
        if self.cache.take().is_some() {
            self.path = path.to_owned();
        }
    }
}

/// Owns the file while the request runs. Losing the result can leave a
/// desktop application with the path, just like an acknowledged handoff.
pub struct ExternalOpen {
    file: ReceivedFile,
    may_have_opened: bool,
}

impl ExternalOpen {
    pub fn finish(mut self, may_have_opened: bool) {
        self.may_have_opened = may_have_opened;
    }
}

impl Drop for ExternalOpen {
    fn drop(&mut self) {
        if self.may_have_opened
            && let Some(cache) = &self.file.cache
            && let Some(directory) = &cache.directory
        {
            directory.handed_out.store(true, Ordering::Relaxed);
        }
    }
}

/// A private directory a download is written into, made before Chromium
/// writes a byte, and the name it is written under there.
///
/// The directory goes once neither this nor the file received into it is
/// used, off the thread that let it go.
#[derive(Debug, Clone)]
pub struct Reserved {
    path: PathBuf,
    cache: Arc<CachedDownload>,
}

impl Reserved {
    /// Makes a directory under `cache` for a download named `suggested`,
    /// which is made safe for a file system. Must run on the runtime that
    /// removes the directory once unused, off the UI thread.
    pub fn create(cache: &Path, suggested: &str) -> io::Result<Self> {
        let directory = CacheDirectory::create(cache)?;
        let name = display_name(suggested);
        Ok(Self {
            path: directory.path().join(name),
            cache: CachedDownload::new(directory),
        })
    }

    /// Where the download is to be written.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Removes the private cache directory synchronously on the current
    /// blocking thread when this is the last handle to it, avoiding a detached
    /// blocking task that UI shutdown could abandon (#8120).
    pub fn cleanup_now(self) {
        if let Ok(mut cached) = Arc::try_unwrap(self.cache)
            && let Some(directory) = cached.directory.take()
        {
            drop(directory);
        }
    }

    /// The download, once written: `written` must be the reserved path, a
    /// regular file of `bytes`. It reads the file, so it runs off the UI
    /// thread.
    pub fn received(self, written: &Path, bytes: u64) -> Result<ReceivedFile, String> {
        if written != self.path {
            return Err("The browser saved the file somewhere else.".to_owned());
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(written)
            .map_err(|_| "The downloaded file is missing.".to_owned())?;
        let metadata = file
            .metadata()
            .map_err(|_| "The downloaded file is missing.".to_owned())?;
        if !metadata.is_file() || metadata.size() != bytes {
            return Err("The downloaded file isn't what the browser wrote.".to_owned());
        }
        let head = crate::file_read::Reader::open(written)
            .and_then(|reader| reader.read_once(PDF_SIGNATURE_WINDOW))
            .unwrap_or_default();
        Ok(ReceivedFile {
            path: self.path,
            bytes,
            is_pdf: is_pdf(&head),
            cache: Some(self.cache),
        })
    }
}

/// How [`save_into`] puts a file into a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// A copy, so other readers can keep using the source during and after
    /// the save, even if the saved copy is edited.
    Copy,
    /// The file itself, when nothing else uses it: it moves out of the cache
    /// without being copied. A file handed to the desktop is copied
    /// instead, since an application may still read it where it was.
    Move,
}

/// Puts a received file into `directory` under its own name or the first
/// free variant, never replacing a file there.
pub fn save_into(
    file: &ReceivedFile,
    directory: &Path,
    placement: Placement,
) -> io::Result<PathBuf> {
    fs::create_dir_all(directory)?;
    let name = file.file_name();
    let (stem, extension) = split_extension(&name);
    let moving = placement == Placement::Move
        && file.cache.as_ref().is_some_and(|cache| !cache.handed_out());
    let candidates = (0..1000).map(|attempt| {
        directory.join(if attempt == 0 {
            name.clone()
        } else {
            format!("{stem} ({attempt}){extension}")
        })
    });
    if moving {
        for candidate in candidates.clone() {
            match fs::hard_link(&file.path, &candidate) {
                Ok(()) => {
                    // The cache's name goes with its directory anyway; this
                    // only frees the space sooner.
                    let _ = fs::remove_file(&file.path);
                    return Ok(candidate);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                // Another file system, or one without links: copy.
                Err(_) => break,
            }
        }
    }
    let source = crate::file_read::Reader::open(&file.path)?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    if file.cache.is_some() {
        options.mode(0o600);
    }
    for candidate in candidates {
        let target = match options.open(&candidate) {
            Ok(target) => target,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        if let Err(error) = source.copy_to(&target) {
            drop(target);
            let _ = fs::remove_file(&candidate);
            return Err(error);
        }
        return Ok(candidate);
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "every name for this file is taken",
    ))
}

fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    }
}

/// Whether `head`, the start of a file, is the start of a PDF.
fn is_pdf(head: &[u8]) -> bool {
    head.windows(5).any(|window| window == b"%PDF-")
}

/// Whether `character` changes the order text is shown in, which would let a
/// name such as `invoice\u{202E}fdp.exe` display as `invoiceexe.pdf`.
fn reorders(character: char) -> bool {
    matches!(
        character,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// The file name shown for a download suggested as `suggested` and written
/// under that name in the cache: sanitized against separators, control
/// characters and bidirectional reordering, falling back to `"download"`.
pub fn display_name(suggested: &str) -> String {
    Some(sanitize(suggested))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "download".to_owned())
}

/// Keeps a name to one path component a file system and a file manager both
/// show plainly: no separators, control characters or leading dots, and no
/// more than [`MAX_FILE_NAME`] bytes.
fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|character| match character {
            '/' | '\\' | ':' => '_',
            character if character.is_control() || reorders(character) => '_',
            character => character,
        })
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('.').trim();
    let mut end = trimmed.len().min(MAX_FILE_NAME);
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_cannot_reorder_how_it_reads() {
        assert_eq!(sanitize("invoice\u{202E}fdp.exe"), "invoice_fdp.exe");
    }

    #[test]
    fn a_long_name_is_cut_on_a_character_boundary() {
        let long = "é".repeat(MAX_FILE_NAME);
        let name = sanitize(&long);
        assert!(name.len() <= MAX_FILE_NAME);
        assert!(name.chars().all(|character| character == 'é'));
    }

    #[test]
    fn a_pdf_is_known_by_its_signature_near_the_start() {
        assert!(is_pdf(b"%PDF-1.7\n"));
        assert!(
            is_pdf(b"\xef\xbb\xbf%PDF-1.4"),
            "a prefix before the signature is allowed"
        );
        assert!(!is_pdf(b"<html>"));
        assert!(!is_pdf(b""));
    }

    /// A download Chromium wrote into a reserved directory.
    fn written(cache: &Path, name: &str, contents: &[u8]) -> ReceivedFile {
        let reserved = Reserved::create(cache, name).unwrap();
        fs::write(reserved.path(), contents).unwrap();
        let path = reserved.path().to_owned();
        reserved.received(&path, contents.len() as u64).unwrap()
    }

    #[tokio::test]
    async fn a_reserved_download_is_named_safely_and_checked_when_written() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let reserved = Reserved::create(&cache, "../.report.zip").unwrap();
        assert_eq!(reserved.path().file_name().unwrap(), "_.report.zip");
        assert_eq!(
            fs::metadata(reserved.path().parent().unwrap())
                .unwrap()
                .mode()
                & 0o777,
            0o700
        );
        fs::write(reserved.path(), b"zip").unwrap();
        let path = reserved.path().to_owned();
        assert!(
            reserved
                .clone()
                .received(&path.with_file_name("other"), 3)
                .is_err()
        );

        let unnamed = Reserved::create(&cache, "...").unwrap();
        assert_eq!(unnamed.path().file_name().unwrap(), "download");
        fs::write(unnamed.path(), b"four").unwrap();
        let unnamed_path = unnamed.path().to_owned();
        assert!(
            unnamed.received(&unnamed_path, 3).is_err(),
            "the size differs"
        );

        let fresh = Reserved::create(&cache, "paper.pdf").unwrap();
        fs::write(fresh.path(), b"%PDF-1.7").unwrap();
        let fresh_path = fresh.path().to_owned();
        let received = fresh.received(&fresh_path, 8).unwrap();
        assert!(received.is_pdf);
        assert_eq!(received.file_name(), "paper.pdf");
    }

    #[tokio::test]
    async fn saving_moves_an_unshared_download_and_copies_a_shared_one() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let downloads = root.path().join("Downloads");
        fs::create_dir_all(&downloads).unwrap();
        fs::write(downloads.join("report.zip"), b"older").unwrap();

        let moved = written(&cache, "report.zip", b"zip");
        let saved = save_into(&moved, &downloads, Placement::Move).unwrap();
        assert_eq!(saved, downloads.join("report (1).zip"));
        assert_eq!(fs::read(&saved).unwrap(), b"zip");
        assert!(!moved.path.exists(), "moved, not copied");
        assert_eq!(fs::read(downloads.join("report.zip")).unwrap(), b"older");

        // Opened on the desktop first: the application may still read it.
        let opened = written(&cache, "data.csv", b"a,b");
        opened.clone().begin_external_open().finish(true);
        let saved = save_into(&opened, &downloads, Placement::Move).unwrap();
        fs::write(&saved, b"edited").unwrap();
        assert_eq!(fs::read(&opened.path).unwrap(), b"a,b");

        let copied = written(&cache, "notes.txt", b"notes");
        let saved = save_into(&copied, &downloads, Placement::Copy).unwrap();
        assert_eq!(fs::read(saved).unwrap(), b"notes");
        assert!(copied.path.exists());
    }

    fn test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn navigating_away_before_the_save_worker_opens_the_source() {
        let root = tempfile::tempdir().unwrap();
        let runtime = test_runtime();
        let preview =
            runtime.block_on(async { written(&root.path().join("cache"), "paper.pdf", b"%PDF-") });
        let source = preview.path.clone();
        let downloads = root.path().join("Downloads");
        fs::create_dir(&downloads).unwrap();
        fs::write(downloads.join("paper.pdf"), b"older").unwrap();

        let worker = preview.clone();
        drop(preview);
        let saved = runtime
            .block_on(async move {
                tokio::task::spawn_blocking(move || save_into(&worker, &downloads, Placement::Copy))
                    .await
                    .unwrap()
            })
            .unwrap();

        assert_eq!(saved.file_name().unwrap(), "paper (1).pdf");
        assert_eq!(fs::read(&saved).unwrap(), b"%PDF-");
        assert_eq!(
            fs::read(saved.with_file_name("paper.pdf")).unwrap(),
            b"older"
        );
        drop(runtime);
        assert!(!source.parent().unwrap().exists());
    }

    #[test]
    fn an_open_overlapping_save_keeps_the_handed_out_path_until_expiry() {
        use crate::browser_cache::{CACHE_LIFETIME, prune};

        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let runtime = test_runtime();
        let mut preview = runtime.block_on(async { written(&cache, "paper.pdf", b"%PDF-") });
        let worker = preview.clone();
        let handed_out = preview.path.clone();
        let opener = preview.clone().begin_external_open();
        let cache_dir = handed_out.parent().unwrap();
        let now = SystemTime::now();
        File::open(cache_dir)
            .unwrap()
            .set_modified(now - CACHE_LIFETIME * 2)
            .unwrap();

        let saved = save_into(&worker, &root.path().join("Downloads"), Placement::Copy).unwrap();
        preview.use_saved_copy(&saved);
        assert_eq!(preview.path, saved);
        drop(preview);
        drop(worker);
        prune(&cache, now);
        fs::write(&saved, b"edited").unwrap();
        assert_eq!(fs::read(&handed_out).unwrap(), b"%PDF-");

        // Shutdown can discard the queued release without running its worker.
        drop(runtime);
        opener.finish(true);
        prune(&cache, now + CACHE_LIFETIME / 2);
        assert_eq!(fs::read(&handed_out).unwrap(), b"%PDF-");
        prune(&cache, now + CACHE_LIFETIME * 2);
        assert!(!cache_dir.exists());
        assert_eq!(fs::read(saved).unwrap(), b"edited");
    }

    #[test]
    fn a_definite_open_failure_releases_the_in_flight_copy() {
        use crate::browser_cache::{CACHE_LIFETIME, prune};

        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let runtime = test_runtime();
        let preview = runtime.block_on(async { written(&cache, "paper.pdf", b"%PDF-") });
        let path = preview.path.clone();
        let open = preview.begin_external_open();
        prune(&cache, SystemTime::now() + CACHE_LIFETIME * 2);
        assert!(path.exists());

        open.finish(false);
        drop(runtime);
        assert!(!path.exists());
    }

    #[test]
    fn an_unconfirmed_open_can_leave_the_copy_with_the_desktop() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let runtime = test_runtime();
        let preview = runtime.block_on(async { written(&cache, "paper.pdf", b"%PDF-") });
        let path = preview.path.clone();
        drop(preview.begin_external_open());
        drop(runtime);
        assert_eq!(fs::read(path).unwrap(), b"%PDF-");
    }

    #[test]
    fn releasing_a_handed_out_cache_unlocks_even_with_a_duplicated_lock_fd() {
        use crate::browser_cache::{CACHE_LIFETIME, prune};

        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let directory = CacheDirectory::create(&cache).unwrap();
        let cache_dir = directory.path().to_path_buf();
        let path = cache_dir.join("paper.pdf");
        fs::write(&path, b"%PDF-").unwrap();
        // Duplicating the lock fd shares the open file description, matching
        // what a concurrent fork() holds until execve() closes O_CLOEXEC fds.
        let inherited_fd = directory.lock.try_clone().unwrap();
        directory.handed_out.store(true, Ordering::Relaxed);
        let now = SystemTime::now();
        drop(directory);

        // Even while `inherited_fd` stays open, explicit `unlock()` released
        // the shared flock so pruning can reclaim the expired cache entry.
        prune(&cache, now + CACHE_LIFETIME * 2);
        assert!(!cache_dir.exists());
        drop(inherited_fd);
    }

    #[test]
    fn cleanup_now_removes_cache_directory_synchronously() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let runtime = test_runtime();
        let reserved = runtime.block_on(async { Reserved::create(&cache, "report.zip").unwrap() });
        let cache_dir = reserved.path().parent().unwrap().to_path_buf();
        assert!(cache_dir.exists());

        // Shut down the runtime first so `cleanup_now` cannot rely on
        // `CachedDownload::drop`'s detached `spawn_blocking`.
        drop(runtime);
        reserved.cleanup_now();
        assert!(!cache_dir.exists());
    }

    #[test]
    fn concurrent_move_saves_of_same_name_stay_distinct() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let downloads = root.path().join("Downloads");
        fs::create_dir(&downloads).unwrap();
        let runtime = test_runtime();
        let first = runtime.block_on(async { written(&cache, "report.zip", b"first") });
        let second = runtime.block_on(async { written(&cache, "report.zip", b"second") });
        let first_dir = first.path.parent().unwrap().to_path_buf();
        let second_dir = second.path.parent().unwrap().to_path_buf();

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (path_a, path_b) = std::thread::scope(|scope| {
            let b1 = Arc::clone(&barrier);
            let d1 = downloads.clone();
            let t1 = scope.spawn(move || {
                b1.wait();
                let saved = save_into(&first, &d1, Placement::Move).unwrap();
                drop(first);
                saved
            });
            let b2 = Arc::clone(&barrier);
            let d2 = downloads.clone();
            let t2 = scope.spawn(move || {
                b2.wait();
                let saved = save_into(&second, &d2, Placement::Move).unwrap();
                drop(second);
                saved
            });
            (t1.join().unwrap(), t2.join().unwrap())
        });

        assert_ne!(path_a, path_b);
        let mut names = [
            path_a.file_name().unwrap().to_string_lossy().into_owned(),
            path_b.file_name().unwrap().to_string_lossy().into_owned(),
        ];
        names.sort();
        assert_eq!(names, ["report (1).zip", "report.zip"]);
        assert_eq!(fs::read(&path_a).unwrap(), b"first");
        assert_eq!(fs::read(&path_b).unwrap(), b"second");
        drop(runtime);
        assert!(!first_dir.exists());
        assert!(!second_dir.exists());
    }
}
