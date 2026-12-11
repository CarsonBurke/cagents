//! A current host receipt authorizes one private transcript, never an arbitrary
//! saved path. Every activation opens and checks the directory and file again.

use std::{
    ffi::CString,
    fs::File,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path, PathBuf},
};

use crate::model::{TerminalId, TranscriptLocationReceipt, TranscriptMetadata};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Unavailable {
    #[error("Current transcript evidence is unavailable")]
    MetadataMissing,
    #[error("The transcript is not in safe private storage")]
    UnsafeStorage,
    #[error("The transcript location has changed")]
    Changed,
    #[error("The desktop could not open the transcript folder")]
    DesktopUnavailable,
    #[error("This terminal saved no output")]
    NothingSaved,
    #[error("The transcript is on a computer whose files this window can't open yet")]
    OnAnotherComputer,
}

fn root() -> Result<PathBuf, Unavailable> {
    crate::instance::project_dirs()
        .map(|dirs| dirs.data_dir().join("transcripts"))
        .ok_or(Unavailable::MetadataMissing)
}

fn open_at(parent: &File, name: &[u8], directory: bool) -> Result<File, Unavailable> {
    let name = CString::new(name).map_err(|_| Unavailable::UnsafeStorage)?;
    let flags = libc::O_RDONLY
        | libc::O_CLOEXEC
        | libc::O_NOFOLLOW
        | libc::O_NONBLOCK
        | if directory { libc::O_DIRECTORY } else { 0 };
    // SAFETY: parent and name remain valid throughout openat; the returned
    // descriptor is transferred exactly once to File.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(Unavailable::UnsafeStorage);
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn directory(path: &Path) -> Result<File, Unavailable> {
    if !path.is_absolute() {
        return Err(Unavailable::UnsafeStorage);
    }
    let mut current = File::open("/").map_err(|_| Unavailable::UnsafeStorage)?;
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => current = open_at(&current, name.as_bytes(), true)?,
            _ => return Err(Unavailable::UnsafeStorage),
        }
    }
    Ok(current)
}

/// Keeps both descriptors alive through desktop activation. On Linux the portal
/// receives the transcript file descriptor and OpenDirectory opens its
/// containing folder; on macOS Finder reveals the descriptor's current path.
pub struct ValidatedTranscript {
    _root: File,
    _file: File,
    #[cfg(feature = "ui")]
    terminal: TerminalId,
    #[cfg(feature = "ui")]
    path: PathBuf,
    receipt: TranscriptLocationReceipt,
}

fn open_in(
    root_path: &Path,
    terminal: TerminalId,
    path: &Path,
) -> Result<ValidatedTranscript, Unavailable> {
    let name = format!("{terminal}.log");
    if path != root_path.join(&name) {
        return Err(Unavailable::UnsafeStorage);
    }
    let root = directory(root_path)?;
    let root_metadata = root.metadata().map_err(|_| Unavailable::UnsafeStorage)?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if !root_metadata.is_dir()
        || root_metadata.uid() != uid
        || root_metadata.mode() & 0o7777 != 0o700
    {
        return Err(Unavailable::UnsafeStorage);
    }
    let file = open_at(&root, name.as_bytes(), false)?;
    let file_metadata = file.metadata().map_err(|_| Unavailable::UnsafeStorage)?;
    if !file_metadata.is_file()
        || file_metadata.uid() != uid
        || file_metadata.mode() & 0o7777 != 0o600
        || file_metadata.nlink() != 1
    {
        return Err(Unavailable::UnsafeStorage);
    }
    let receipt = TranscriptLocationReceipt {
        root_device: root_metadata.dev(),
        root_inode: root_metadata.ino(),
        file_device: file_metadata.dev(),
        file_inode: file_metadata.ino(),
    };
    Ok(ValidatedTranscript {
        _root: root,
        _file: file,
        #[cfg(feature = "ui")]
        terminal,
        #[cfg(feature = "ui")]
        path: path.to_owned(),
        receipt,
    })
}

#[cfg(feature = "host")]
pub fn capture(terminal: TerminalId, path: &Path, writer: &File) -> Option<ValidatedTranscript> {
    capture_in(&root().ok()?, terminal, path, writer)
}

#[cfg(any(feature = "host", test))]
fn capture_in(
    root: &Path,
    terminal: TerminalId,
    path: &Path,
    writer: &File,
) -> Option<ValidatedTranscript> {
    let validated = open_in(root, terminal, path).ok()?;
    let original = writer.metadata().ok()?;
    // The pathname is not the source of truth: a replacement must never
    // receive a newly minted receipt for a different writer's transcript.
    if (original.dev(), original.ino())
        != (validated.receipt.file_device, validated.receipt.file_inode)
    {
        return None;
    }
    Some(validated)
}

pub fn open(
    terminal: TerminalId,
    metadata: &TranscriptMetadata,
) -> Result<ValidatedTranscript, Unavailable> {
    open_with_receipt(&root()?, terminal, metadata)
}

/// A terminal's earlier output after its daemon is gone, so no host can issue a
/// receipt. The path comes from the identity and never from saved state, and
/// `open_in` applies the same ownership and mode checks. An empty file holds no
/// earlier output to reach, so it isn't offered as if it did.
pub fn open_without_host(terminal: TerminalId) -> Result<ValidatedTranscript, Unavailable> {
    open_without_host_in(&root()?, terminal)
}

fn open_without_host_in(
    root: &Path,
    terminal: TerminalId,
) -> Result<ValidatedTranscript, Unavailable> {
    let validated = open_in(root, terminal, &root.join(format!("{terminal}.log")))?;
    let saved = validated
        ._file
        .metadata()
        .map_err(|_| Unavailable::UnsafeStorage)?;
    if saved.len() == 0 {
        return Err(Unavailable::NothingSaved);
    }
    Ok(validated)
}

fn open_with_receipt(
    root: &Path,
    terminal: TerminalId,
    metadata: &TranscriptMetadata,
) -> Result<ValidatedTranscript, Unavailable> {
    let receipt = metadata.location.ok_or(Unavailable::MetadataMissing)?;
    let validated = open_in(root, terminal, &metadata.path)?;
    if validated.receipt != receipt {
        return Err(Unavailable::Changed);
    }
    Ok(validated)
}

impl ValidatedTranscript {
    #[cfg(any(feature = "host", test))]
    pub fn receipt(&self) -> TranscriptLocationReceipt {
        self.receipt
    }
    #[cfg(feature = "ui")]
    pub async fn reveal(self) -> Result<(), Unavailable> {
        use std::time::Duration;
        // Recheck immediately before activation; creating a task is not a
        // reservation of the directory or pathname.
        let current = open_in(&root()?, self.terminal, &self.path)?;
        if current.receipt != self.receipt {
            return Err(Unavailable::Changed);
        }
        tokio::time::timeout(Duration::from_secs(5), current.show_in_file_manager())
            .await
            .map_err(|_| Unavailable::DesktopUnavailable)?
    }

    /// The portal receives the validated descriptor itself, so the folder it
    /// opens is the one this check approved, whatever the path names by then.
    #[cfg(all(feature = "ui", target_os = "linux"))]
    async fn show_in_file_manager(&self) -> Result<(), Unavailable> {
        let request = ashpd::desktop::open_uri::OpenDirectoryRequest::default()
            .send(&self._file)
            .await
            .map_err(|_| Unavailable::DesktopUnavailable)?;
        request
            .response()
            .map_err(|_| Unavailable::DesktopUnavailable)
    }

    /// Finder takes a path, not a descriptor, so this is weaker than the Linux
    /// portal: the kernel's current path for the validated file is handed to
    /// `open -R`, and a rename between that lookup and Finder's would reveal
    /// whatever then holds the name. Finder only selects the item in its
    /// folder, so the cost of that race is showing the wrong folder, never
    /// opening or running the file.
    #[cfg(all(feature = "ui", target_os = "macos"))]
    async fn show_in_file_manager(&self) -> Result<(), Unavailable> {
        let path =
            crate::descriptor::path_of(&self._file).map_err(|_| Unavailable::DesktopUnavailable)?;
        let status = tokio::process::Command::new("/usr/bin/open")
            .arg("-R")
            .arg("--")
            .arg(path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .status()
            .await
            .map_err(|_| Unavailable::DesktopUnavailable)?;
        if status.success() {
            Ok(())
        } else {
            Err(Unavailable::DesktopUnavailable)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    fn temporary_directory_in(parent: &Path) -> tempfile::TempDir {
        // The positive fixture must not inherit symlink components from TMPDIR.
        // Production deliberately refuses those components when opening storage.
        tempfile::tempdir_in(parent.canonicalize().unwrap()).unwrap()
    }

    fn temporary_directory() -> tempfile::TempDir {
        temporary_directory_in(&tempfile::env::temp_dir())
    }

    #[test]
    fn an_empty_file_is_no_transcript_to_offer_without_a_host() {
        let (root, terminal, path) = fixture();
        fs::write(&path, b"").unwrap();
        assert_eq!(
            open_without_host_in(root.path(), terminal).err(),
            Some(Unavailable::NothingSaved)
        );
        fs::write(&path, b"output\n").unwrap();
        assert!(open_without_host_in(root.path(), terminal).is_ok());
    }

    fn fixture() -> (tempfile::TempDir, TerminalId, PathBuf) {
        fixture_in(&tempfile::env::temp_dir())
    }

    fn fixture_in(parent: &Path) -> (tempfile::TempDir, TerminalId, PathBuf) {
        let root = temporary_directory_in(parent);
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let terminal = TerminalId::new();
        let file = root.path().join(format!("{terminal}.log"));
        fs::write(&file, "private transcript contents").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        (root, terminal, file)
    }

    #[test]
    fn a_transcript_with_no_host_still_needs_its_identity_and_private_mode() {
        let (root, terminal, file) = fixture();
        assert!(open_without_host_in(root.path(), terminal).is_ok());
        // Another terminal's identity names no file here.
        assert!(open_without_host_in(root.path(), TerminalId::new()).is_err());
        // A readable-by-others file is refused, with or without a receipt.
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(open_without_host_in(root.path(), terminal).is_err());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        // A symlink in its place is refused.
        fs::remove_file(&file).unwrap();
        let elsewhere = root.path().join("elsewhere");
        fs::write(&elsewhere, "other").unwrap();
        fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&elsewhere, &file).unwrap();
        assert!(open_without_host_in(root.path(), terminal).is_err());
    }

    #[test]
    fn fixture_under_symlinked_temporary_parent_uses_physical_path() {
        let parent = temporary_directory();
        let physical = parent.path().join("physical");
        fs::create_dir(&physical).unwrap();
        let alias = parent.path().join("alias");
        symlink(&physical, &alias).unwrap();

        let (root, terminal, path) = fixture_in(&alias);
        assert_eq!(root.path(), root.path().canonicalize().unwrap());
        assert_eq!(root.path().parent(), Some(physical.as_path()));
        let root_metadata = fs::metadata(root.path()).unwrap();
        let file_metadata = fs::metadata(&path).unwrap();
        let opened = open_in(root.path(), terminal, &path).unwrap();
        assert_eq!(
            (opened.receipt.root_device, opened.receipt.root_inode),
            (root_metadata.dev(), root_metadata.ino())
        );
        assert_eq!(
            (opened.receipt.file_device, opened.receipt.file_inode),
            (file_metadata.dev(), file_metadata.ino())
        );

        let lexical_root = alias.join(root.path().file_name().unwrap());
        let lexical_path = lexical_root.join(path.file_name().unwrap());
        assert!(matches!(
            open_in(&lexical_root, terminal, &lexical_path),
            Err(Unavailable::UnsafeStorage)
        ));
    }

    #[test]
    fn exact_private_file_keeps_root_and_file_descriptors() {
        let (root, terminal, path) = fixture();
        let opened = open_in(root.path(), terminal, &path).unwrap();
        assert_eq!(
            opened._root.metadata().unwrap().ino(),
            opened.receipt.root_inode
        );
        assert_eq!(
            opened._file.metadata().unwrap().ino(),
            opened.receipt.file_inode
        );
        assert!(open_in(root.path(), TerminalId::new(), &path).is_err());
        assert!(open_in(root.path(), terminal, &root.path().join("other.log")).is_err());
    }

    #[test]
    fn symbolic_links_hard_links_and_public_storage_are_unavailable() {
        let (root, terminal, path) = fixture();
        let original = root.path().join("original");
        fs::rename(&path, &original).unwrap();
        symlink(&original, &path).unwrap();
        assert!(open_in(root.path(), terminal, &path).is_err());
        fs::remove_file(&path).unwrap();
        fs::hard_link(&original, &path).unwrap();
        assert!(open_in(root.path(), terminal, &path).is_err());
        fs::remove_file(&original).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(open_in(root.path(), terminal, &path).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(open_in(root.path(), terminal, &path).is_err());
    }

    #[test]
    fn replacing_file_or_root_changes_receipt_even_with_same_contents() {
        let (root, terminal, path) = fixture();
        let before = open_in(root.path(), terminal, &path).unwrap();
        let mut metadata = TranscriptMetadata {
            path: path.clone(),
            byte_len: 0,
            durable_offset: 0,
            updated_at_unix_ms: 0,
            location: None,
        };
        assert!(matches!(
            open_with_receipt(root.path(), terminal, &metadata),
            Err(Unavailable::MetadataMissing)
        ));
        metadata.location = Some(before.receipt);
        assert!(open_with_receipt(root.path(), terminal, &metadata).is_ok());
        let old = root.path().join("old");
        fs::rename(&path, &old).unwrap();
        fs::copy(&old, &path).unwrap();
        assert_ne!(
            before.receipt,
            open_in(root.path(), terminal, &path).unwrap().receipt
        );
        assert!(matches!(
            open_with_receipt(root.path(), terminal, &metadata),
            Err(Unavailable::Changed)
        ));
        let parent = temporary_directory();
        let alias = parent.path().join("transcripts");
        symlink(root.path(), &alias).unwrap();
        assert!(open_in(&alias, terminal, &alias.join(path.file_name().unwrap())).is_err());
    }

    #[test]
    fn replacing_private_root_invalidates_receipt() {
        let parent = temporary_directory();
        let root = parent.path().join("transcripts");
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let terminal = TerminalId::new();
        let path = root.join(format!("{terminal}.log"));
        fs::write(&path, "same bytes").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let receipt = open_in(&root, terminal, &path).unwrap().receipt;
        let metadata = TranscriptMetadata {
            path: path.clone(),
            byte_len: 10,
            durable_offset: 0,
            updated_at_unix_ms: 0,
            location: Some(receipt),
        };
        let previous = parent.path().join("previous");
        fs::rename(&root, &previous).unwrap();
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        fs::rename(previous.join(path.file_name().unwrap()), &path).unwrap();
        assert!(matches!(
            open_with_receipt(&root, terminal, &metadata),
            Err(Unavailable::Changed)
        ));
    }

    #[test]
    fn replacing_path_cannot_mint_a_receipt_for_the_original_writer() {
        let (root, terminal, path) = fixture();
        let original = File::open(&path).unwrap();
        let anchor = capture_in(root.path(), terminal, &path, &original).unwrap();
        fs::rename(&path, root.path().join("previous.log")).unwrap();
        fs::write(&path, "replacement contents").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(capture_in(root.path(), terminal, &path, &original).is_none());
        let metadata = TranscriptMetadata {
            path,
            byte_len: 0,
            durable_offset: 0,
            updated_at_unix_ms: 0,
            location: Some(anchor.receipt()),
        };
        assert!(matches!(
            open_with_receipt(root.path(), terminal, &metadata),
            Err(Unavailable::Changed)
        ));
        fs::remove_file(root.path().join("previous.log")).unwrap();
        drop(original);
        assert_eq!(anchor._file.metadata().unwrap().nlink(), 0);
        assert_eq!(
            anchor._file.metadata().unwrap().ino(),
            anchor.receipt().file_inode
        );
    }
}
