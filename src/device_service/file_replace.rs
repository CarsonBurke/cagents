//! Saves over a device file whatever it holds, by its digest.
//!
//! The device's editor compares whole texts, so it saves only text up to
//! [`super::MAX_TEXT_BYTES`]. A copy of anything else, such as an image or a
//! document, saves back in two steps: [`super::file_upload`] sends the new
//! content to the device's private store, then [`Request::Replace`] publishes
//! it over the file, only while that is still the exact version, by revision
//! and SHA-256, the copy was taken from.
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::editor::Saved;
use crate::{fs_safety::FileRevision, terminal_ipc::capabilities::Capability};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// Which version of the file the device holds.
    Look { root: PathBuf, path: PathBuf },
    Replace {
        root: PathBuf,
        path: PathBuf,
        /// The lowercase SHA-256 and revision of the version to replace.
        expected: String,
        revision: FileRevision,
        /// Where the device's upload store keeps the new content, which it
        /// holds no longer once this is answered. `None` for no content at
        /// all, which the store doesn't take.
        staged: Option<PathBuf>,
        /// The new content's lowercase SHA-256.
        sha256: String,
    },
}

impl crate::terminal_ipc::named::Operation for Request {
    const CAPABILITY: Capability = Capability::DeviceFileReplace;
    type Reply = Reply;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Looked(Looked),
    Replaced(Saved),
}

/// The version of a file a device holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Looked {
    pub sha256: String,
    pub revision: FileRevision,
}

/// Looks, or replaces. Reading, copying and hashing a large file takes a
/// while, so `admit` is asked, with no lock held, only for the moment the new
/// content takes the file's place, and what it answers is held until then.
#[cfg(feature = "host")]
pub fn execute<G>(
    request: Request,
    admit: impl FnOnce() -> Result<G, String>,
) -> Result<Reply, String> {
    let store = super::file_upload::store_directory()
        .ok_or("This device has no application data folder for files sent to it.")?;
    execute_in(&store, request, admit)
}

#[cfg(feature = "host")]
fn execute_in<G>(
    store: &std::path::Path,
    request: Request,
    admit: impl FnOnce() -> Result<G, String>,
) -> Result<Reply, String> {
    match request {
        Request::Look { root, path } => {
            let root = crate::fs_safety::Root::open(&root).map_err(|error| error.to_string())?;
            // Said before anyone edits a copy of it.
            refuse_database(&glance(&root, &path)?.0)?;
            look(&root, &path).map(Reply::Looked)
        }
        Request::Replace {
            root,
            path,
            expected,
            revision,
            staged,
            sha256,
        } => {
            let expected = Looked {
                sha256: expected,
                revision,
            };
            let replaced = replace(
                store,
                &root,
                &path,
                &expected,
                staged.as_deref(),
                &sha256,
                admit,
            );
            // Nothing else names it, whatever came of the save.
            if let Some(staged) = &staged
                && let Err(error) = super::file_upload::remove(store, staged)
            {
                tracing::warn!(%error, "could not remove a saved file's upload");
            }
            replaced.map(Reply::Replaced)
        }
    }
}

#[cfg(feature = "host")]
fn changed_while_read(error: std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::WouldBlock {
        "file changed while it was being read".into()
    } else {
        error.to_string()
    }
}

#[cfg(feature = "host")]
fn look(root: &crate::fs_safety::Root, path: &std::path::Path) -> Result<Looked, String> {
    let mut file =
        crate::file_read::Reader::open_beneath(root, path).map_err(|error| error.to_string())?;
    if !file.info.regular {
        return Err("only regular files can be saved".into());
    }
    let (sha256, revision) = file.digest_versioned().map_err(changed_while_read)?;
    Ok(Looked { sha256, revision })
}

/// New content read to its end only while it has the digest it was sent with.
#[cfg(feature = "host")]
struct Checked<'a, R> {
    content: R,
    hasher: sha2::Sha256,
    sha256: &'a str,
}

#[cfg(feature = "host")]
impl<R: std::io::Read> std::io::Read for Checked<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        use sha2::Digest;
        if buffer.is_empty() {
            return Ok(0);
        }
        let count = self.content.read(buffer)?;
        if count > 0 {
            self.hasher.update(&buffer[..count]);
        } else if crate::digest::hex(&self.hasher.clone().finalize()) != self.sha256 {
            return Err(std::io::Error::other(
                "this computer's copy changed while it was sent",
            ));
        }
        Ok(count)
    }
}

/// What a SQLite database starts with.
#[cfg(feature = "host")]
const SQLITE_HEADER: &[u8] = b"SQLite format 3\0";

/// The file's revision and first bytes, read without opening it in this
/// process, where closing it could release a database's locks.
#[cfg(feature = "host")]
fn glance(
    root: &crate::fs_safety::Root,
    path: &std::path::Path,
) -> Result<(Vec<u8>, FileRevision), String> {
    crate::file_read::Reader::open_beneath(root, path)
        .map_err(|error| error.to_string())?
        .read_versioned(SQLITE_HEADER.len() as u64)
        .map_err(changed_while_read)
}

#[cfg(feature = "host")]
fn refuse_database(start: &[u8]) -> Result<(), String> {
    if start == SQLITE_HEADER {
        return Err(
            "it's a database, which something may be using, so it isn't replaced whole".into(),
        );
    }
    Ok(())
}

#[cfg(feature = "host")]
fn replace<G>(
    store: &std::path::Path,
    root: &std::path::Path,
    path: &std::path::Path,
    expected: &Looked,
    staged: Option<&std::path::Path>,
    sha256: &str,
    admit: impl FnOnce() -> Result<G, String>,
) -> Result<Saved, String> {
    let staged = staged
        .map(|staged| super::file_upload::open_stored(store, staged))
        .transpose()
        .map_err(|error| format!("the device no longer has the content it was sent: {error}"))?;
    let (root, canonical) = super::editor_write_root(root).map_err(|error| error.to_string())?;
    let target = canonical.join(path);
    let lock = super::mutation_lock(target.clone());
    let mut held = None;
    let changed = || super::FILE_CHANGED.to_owned();
    super::verify_editor_write_root(&root, &canonical).map_err(|error| error.to_string())?;
    // Its revision alone refuses early, before the content is copied; the
    // whole version is compared just before the new one takes its place.
    let (start, revision) = glance(&root, path)?;
    if revision != expected.revision {
        return Err(changed());
    }
    refuse_database(&start)?;
    if let Some(staged) = &staged {
        let needed = staged.metadata().map_err(|error| error.to_string())?.len();
        let room = super::file_upload::disk_room(target.parent().unwrap_or(&canonical))?;
        if needed > room {
            return Err(format!(
                "the device doesn't have room for it ({} needed, {} free)",
                super::file_upload::size_label(needed),
                super::file_upload::size_label(room)
            ));
        }
    }
    let content: Box<dyn std::io::Read> = match staged {
        Some(staged) => Box::new(staged),
        None => Box::new(std::io::empty()),
    };
    let published = crate::repository::editor_file::publish_replacement(
        &root,
        path,
        Checked {
            content,
            hasher: Default::default(),
            sha256,
        },
        || {
            if look(&root, path)? != *expected {
                return Err(changed());
            }
            // Admission first, as the editor's saves take them: waiting for
            // it under the lock would hold those saves, and what waits for
            // them, up.
            let admitted = admit()?;
            held = Some((
                lock.lock().unwrap_or_else(|poison| poison.into_inner()),
                admitted,
            ));
            // Any change since the look above, even to the same content,
            // is another revision.
            if glance(&root, path)?.1 != expected.revision {
                return Err(changed());
            }
            super::verify_editor_write_root(&root, &canonical).map_err(|error| error.to_string())
        },
        // Its version alone, which is compared anyway: reading a large file
        // again would hold up a shutdown waiting for this admission.
        |_, _| true,
        crate::fs_safety::sync_directory,
    )
    .map_err(super::replace_refusal)?;
    // Rename can change ctime, so this is read after publication, while the
    // lock still orders cagents' saves.
    let revision = FileRevision::of(&published.file).ok();
    drop(held);
    Ok(Saved {
        revision,
        durability_error: published.durability_error,
    })
}

/// Why a save by digest didn't happen.
#[cfg(feature = "ui")]
pub enum Failure {
    /// The device's cagents predates these saves, so nothing was sent.
    Outdated,
    /// The device's file is as it was.
    Failed(String),
    /// Asked for without hearing how it went, so it may have happened.
    Unanswered(String),
}

#[cfg(feature = "ui")]
fn client() -> Result<crate::control::ControlClient, Failure> {
    able(super::editor_client().map_err(Failure::Failed)?)
}

/// `client`, whose daemon must know these saves.
#[cfg(feature = "ui")]
fn able(client: crate::control::ControlClient) -> Result<crate::control::ControlClient, Failure> {
    if client.supports(Capability::DeviceFileReplace) {
        Ok(client)
    } else {
        Err(Failure::Outdated)
    }
}

#[cfg(feature = "ui")]
fn request(
    client: &mut crate::control::ControlClient,
    request: Request,
    failed: impl FnOnce(crate::control::ControlError) -> Failure,
) -> Result<Reply, Failure> {
    client
        .request_named_until(
            request,
            std::time::Instant::now() + crate::control::DEVICE_OPERATION_DEADLINE,
        )
        .map_err(failed)?
        .ok_or(Failure::Outdated)
}

/// Why a look, which changes nothing, failed.
#[cfg(feature = "ui")]
fn unseen(error: crate::control::ControlError) -> Failure {
    Failure::Failed(super::reader_message(error))
}

/// Why asking to replace the file failed.
#[cfg(feature = "ui")]
fn unreplaced(error: crate::control::ControlError) -> Failure {
    let failure = super::editor_save_failure(error);
    if failure.outcome_unknown {
        Failure::Unanswered(failure.message)
    } else {
        Failure::Failed(failure.message)
    }
}

#[cfg(feature = "ui")]
const UNEXPECTED: &str = "Unexpected device file reply";

/// Which version of `path` in `root` the selected device holds. It reads the
/// whole file to say, which `cancel` ends the wait for.
#[cfg(feature = "ui")]
pub fn request_look(
    root: PathBuf,
    path: PathBuf,
    cancel: &crate::process::CancellationToken,
) -> Result<Looked, Failure> {
    let (client, _hang_up) =
        super::connect_unless(cancel, super::reader_message).map_err(Failure::Failed)?;
    match request(&mut able(client)?, Request::Look { root, path }, unseen)? {
        Reply::Looked(looked) => Ok(looked),
        Reply::Replaced(_) => Err(Failure::Failed(UNEXPECTED.into())),
    }
}

/// Whether the device, holding `looked`, needs no save of `sha256` over
/// `expected`: an earlier one whose answer was lost left it there. A file
/// still at `expected` is replaced even by the same content. That takes back
/// an unanswered save the device may still be carrying out, which only a new
/// revision refuses.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
fn already_saved(looked: &Looked, expected: &Looked, sha256: &str) -> bool {
    looked.sha256 == sha256 && looked != expected
}

/// Sends what `copy` holds to the selected device, over the version of
/// `path` in `root` that is `expected`, while the copy still has the digest
/// `sha256`. `sent` hears the bytes the device holds of how many.
#[cfg(feature = "ui")]
pub fn request_replace(
    copy: &std::path::Path,
    root: PathBuf,
    path: PathBuf,
    expected: Looked,
    sha256: String,
    sent: impl FnMut(u64, u64),
) -> Result<Saved, Failure> {
    // Asked before a large file is sent to a device that can't publish it,
    // that changed its version, or that holds this one since a save whose
    // answer was lost.
    let look = Request::Look {
        root: root.clone(),
        path: path.clone(),
    };
    let Reply::Looked(looked) = request(&mut client()?, look, unseen)? else {
        return Err(Failure::Failed(UNEXPECTED.into()));
    };
    if already_saved(&looked, &expected, &sha256) {
        return Ok(Saved {
            revision: Some(looked.revision),
            durability_error: None,
        });
    }
    if looked != expected {
        return Err(Failure::Failed(
            "file changed on the device; reload before saving".into(),
        ));
    }
    let empty = std::fs::metadata(copy)
        .map_err(|error| Failure::Failed(format!("Cannot read {}: {error}", copy.display())))?
        .len()
        == 0;
    let staged = if empty {
        None
    } else {
        Some(super::file_upload::send_saved(copy, &sha256, sent).map_err(Failure::Failed)?)
    };
    // On a connection of its own: the transfer can outlast an idle one.
    let replaced = request(
        &mut client()?,
        Request::Replace {
            root,
            path,
            expected: expected.sha256,
            revision: expected.revision,
            staged,
            sha256,
        },
        unreplaced,
    )?;
    match replaced {
        Reply::Replaced(saved) => Ok(saved),
        Reply::Looked(_) => Err(Failure::Unanswered(UNEXPECTED.into())),
    }
}

#[cfg(all(test, feature = "host"))]
mod tests {
    use super::*;
    use crate::digest::sha256_hex;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    struct Device {
        _directory: tempfile::TempDir,
        root: PathBuf,
        store: PathBuf,
    }

    impl Device {
        fn holding(content: &[u8]) -> Self {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let root = directory.path().join("project");
            let store = directory.path().join("store");
            std::fs::create_dir(&root).unwrap();
            std::fs::create_dir(&store).unwrap();
            std::fs::write(root.join("logo.png"), content).unwrap();
            Self {
                _directory: directory,
                root,
                store,
            }
        }

        fn stage(&self, content: &[u8]) -> PathBuf {
            let folder = self.store.join(uuid::Uuid::new_v4().simple().to_string());
            std::fs::create_dir(&folder).unwrap();
            let staged = folder.join("logo.png");
            std::fs::write(&staged, content).unwrap();
            staged
        }

        fn look(&self) -> Looked {
            let Ok(Reply::Looked(looked)) = execute_in(
                &self.store,
                Request::Look {
                    root: self.root.clone(),
                    path: "logo.png".into(),
                },
                || Ok(()),
            ) else {
                panic!("the device names the version it holds");
            };
            looked
        }

        fn replace(
            &self,
            expected: Looked,
            staged: Option<PathBuf>,
            sha256: String,
        ) -> Result<Saved, String> {
            self.replace_admitted(expected, staged, sha256, || Ok(()))
        }

        fn replace_admitted(
            &self,
            expected: Looked,
            staged: Option<PathBuf>,
            sha256: String,
            admit: impl FnOnce() -> Result<(), String>,
        ) -> Result<Saved, String> {
            match execute_in(
                &self.store,
                Request::Replace {
                    root: self.root.clone(),
                    path: "logo.png".into(),
                    expected: expected.sha256,
                    revision: expected.revision,
                    staged,
                    sha256,
                },
                admit,
            )? {
                Reply::Replaced(saved) => Ok(saved),
                Reply::Looked(_) => panic!("a save's reply"),
            }
        }

        fn file(&self) -> PathBuf {
            self.root.join("logo.png")
        }

        fn names(&self, folder: &Path) -> usize {
            std::fs::read_dir(folder).unwrap().count()
        }
    }

    #[test]
    fn a_save_replaces_the_version_it_was_taken_from_and_keeps_its_mode() {
        let device = Device::holding(b"\0old");
        std::fs::set_permissions(device.file(), std::fs::Permissions::from_mode(0o640)).unwrap();
        let before = device.look();
        assert_eq!(before.sha256, sha256_hex(b"\0old"));
        let staged = device.stage(b"\0new content");
        let saved = device
            .replace(before, Some(staged), sha256_hex(b"\0new content"))
            .unwrap();
        assert_eq!(std::fs::read(device.file()).unwrap(), b"\0new content");
        let mode = std::fs::metadata(device.file())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o640);
        let after = device.look();
        assert_eq!(saved.revision, Some(after.revision));
        assert_eq!(device.names(&device.store), 0, "the upload is removed");
        assert_eq!(device.names(&device.root), 1, "nothing is left beside it");

        // A save of nothing needs no upload.
        device.replace(after, None, sha256_hex(b"")).unwrap();
        assert_eq!(std::fs::read(device.file()).unwrap(), b"");
    }

    #[test]
    fn a_file_changed_since_or_content_that_is_not_what_was_sent_is_refused() {
        let device = Device::holding(b"\0old");
        let before = device.look();
        std::fs::write(device.root.join("theirs"), b"\0old").unwrap();
        std::fs::rename(device.root.join("theirs"), device.file()).unwrap();
        let refused = device
            .replace(before, Some(device.stage(b"\0mine")), sha256_hex(b"\0mine"))
            .unwrap_err();
        assert!(refused.contains("file changed on the device"), "{refused}");

        // A revision that matches doesn't excuse other content.
        let mut wrong = device.look();
        wrong.sha256 = sha256_hex(b"something else");
        let refused = device
            .replace(wrong, Some(device.stage(b"\0mine")), sha256_hex(b"\0mine"))
            .unwrap_err();
        assert!(refused.contains("file changed on the device"), "{refused}");

        let refused = device
            .replace(
                device.look(),
                Some(device.stage(b"\0saved again")),
                sha256_hex(b"\0mine"),
            )
            .unwrap_err();
        assert!(
            refused.contains("copy changed while it was sent"),
            "{refused}"
        );

        assert_eq!(std::fs::read(device.file()).unwrap(), b"\0old");
        assert_eq!(device.names(&device.root), 1, "no temporary file stays");
        assert_eq!(device.names(&device.store), 0, "a refused upload goes too");
    }

    #[test]
    fn a_version_that_arrives_as_the_save_lands_is_refused_and_stays() {
        let device = Device::holding(b"\0old");
        let other = device.file();
        crate::repository::editor_file::fixture_before_exchange(move || {
            std::fs::write(other, b"\0newer").unwrap();
        });
        let refused = device
            .replace(
                device.look(),
                Some(device.stage(b"\0mine")),
                sha256_hex(b"\0mine"),
            )
            .unwrap_err();
        assert!(refused.contains("file changed on the device"), "{refused}");
        assert_eq!(std::fs::read(device.file()).unwrap(), b"\0newer");
        assert_eq!(device.names(&device.root), 1, "nothing is left beside it");
    }

    /// Only a file the upload store itself keeps is taken, or removed.
    #[test]
    fn content_from_outside_the_upload_store_is_refused_and_left_alone() {
        let device = Device::holding(b"\0old");
        let outside = device.root.join("private");
        std::fs::write(&outside, b"\0private").unwrap();
        let through = device.stage(b"\0x").parent().unwrap().join("linked");
        std::os::unix::fs::symlink(&outside, &through).unwrap();
        for staged in [outside.clone(), through] {
            let refused = device.replace(device.look(), Some(staged), sha256_hex(b"\0private"));
            assert!(refused.is_err());
            assert_eq!(std::fs::read(device.file()).unwrap(), b"\0old");
        }
        assert_eq!(std::fs::read(&outside).unwrap(), b"\0private");
    }

    /// Admission is asked last, with the save lock free, and what changed
    /// while it was waited for is still refused.
    #[test]
    fn a_save_is_admitted_only_as_it_takes_the_files_place() {
        let device = Device::holding(b"\0old");
        let refused = device
            .replace_admitted(
                device.look(),
                Some(device.stage(b"\0mine")),
                sha256_hex(b"\0mine"),
                || Err("shutting down".into()),
            )
            .unwrap_err();
        assert_eq!(refused, "shutting down");
        assert_eq!(std::fs::read(device.file()).unwrap(), b"\0old");
        assert_eq!(device.names(&device.root), 1, "no temporary file stays");

        let refused = device
            .replace_admitted(
                device.look(),
                Some(device.stage(b"\0mine")),
                sha256_hex(b"\0mine"),
                || {
                    let lock = super::super::mutation_lock(device.file());
                    assert!(lock.try_lock().is_ok(), "an editor's save isn't held up");
                    std::fs::write(device.root.join("theirs"), b"\0old").unwrap();
                    std::fs::rename(device.root.join("theirs"), device.file()).unwrap();
                    Ok(())
                },
            )
            .unwrap_err();
        assert!(refused.contains("file changed on the device"), "{refused}");
    }

    /// The person undoes an edit while the device still carries out its save,
    /// which nobody hears the answer of: the original goes over itself, and
    /// the edit can't follow it.
    #[test]
    fn an_edit_undone_during_its_save_is_not_published_after_the_original() {
        let device = Device::holding(b"\0original");
        let before = device.look();
        let original = sha256_hex(b"\0original");
        let refused = device
            .replace_admitted(
                before.clone(),
                Some(device.stage(b"\0edit")),
                sha256_hex(b"\0edit"),
                || {
                    assert!(!already_saved(&device.look(), &before, &original));
                    device
                        .replace(
                            before.clone(),
                            Some(device.stage(b"\0original")),
                            original.clone(),
                        )
                        .map(drop)
                },
            )
            .unwrap_err();
        assert!(refused.contains("file changed on the device"), "{refused}");
        assert_eq!(std::fs::read(device.file()).unwrap(), b"\0original");

        // Its new version answers for a save of it whose answer was lost.
        assert!(already_saved(&device.look(), &before, &original));
    }

    #[test]
    fn a_database_is_neither_offered_nor_replaced() {
        let device = Device::holding(b"SQLite format 3\0pages");
        let refused = execute_in(
            &device.store,
            Request::Look {
                root: device.root.clone(),
                path: "logo.png".into(),
            },
            || Ok(()),
        )
        .unwrap_err();
        assert!(refused.contains("a database"), "{refused}");

        // As it is for a file that became one after it was opened.
        let root = crate::fs_safety::Root::open(&device.root).unwrap();
        let held = look(&root, Path::new("logo.png")).unwrap();
        let refused = device
            .replace(held, Some(device.stage(b"\0mine")), sha256_hex(b"\0mine"))
            .unwrap_err();
        assert!(refused.contains("a database"), "{refused}");
    }
}
