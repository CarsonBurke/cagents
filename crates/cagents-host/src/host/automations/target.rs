//! Consent follows the directory itself. The device number in stat is only
//! stable for the life of a mount on some filesystems.
use std::{fs::File, io, path::Path, sync::Arc};

use serde::{Deserialize, Serialize};

use crate::{
    automations::{DirectoryIdentity, StartProblem},
    host::agent_execution::working_directory,
    model::BootId,
};

/// Why a target can't be used, in words for the person, and which problem that
/// is.
pub(super) type Refusal = (String, StartProblem);

/// Private evidence in the automation revision and agent policy records.
/// Legacy records have just device and inode and still require an exact match.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Identity {
    #[serde(flatten)]
    raw: DirectoryIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fingerprint: Option<Fingerprint>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Fingerprint {
    boot: BootId,
    filesystem: [i32; 2],
    filesystem_type: u64,
    created: std::time::Duration,
}

impl From<DirectoryIdentity> for Identity {
    fn from(raw: DirectoryIdentity) -> Self {
        Self {
            raw,
            fingerprint: None,
        }
    }
}

impl Identity {
    pub(in crate::host) fn capture(directory: &File) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let metadata = directory.metadata()?;
        Ok(Self {
            raw: DirectoryIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
            fingerprint: fingerprint(directory, &metadata),
        })
    }

    pub(in crate::host) fn matches(&self, found: &Self) -> bool {
        self.doubt(found).is_none()
    }

    /// Why `found` isn't taken for the directory saved here. A directory is
    /// only called another one on evidence that a restart keeps.
    fn doubt(&self, found: &Self) -> Option<StartProblem> {
        use StartProblem::{FolderDifferent as Different, FolderUnconfirmed as Unconfirmed};
        let device_changed = self.raw.device != found.raw.device;
        let inode_changed = self.raw.inode != found.raw.inode;
        match (&self.fingerprint, &found.fingerprint) {
            (Some(saved), Some(current)) => {
                if inode_changed
                    || saved.filesystem != current.filesystem
                    || saved.filesystem_type != current.filesystem_type
                    || saved.created != current.created
                {
                    Some(Different)
                } else {
                    // The device keeps its number while this boot lasts.
                    (saved.boot == current.boot && device_changed).then_some(Unconfirmed)
                }
            }
            // A filesystem without lasting evidence may number its
            // directories anew too when it is mounted again.
            (_, None) if device_changed => Some(Unconfirmed),
            _ if inode_changed => Some(Different),
            (None, _) => device_changed.then_some(Unconfirmed),
            (Some(_), None) => Some(Unconfirmed),
        }
    }

    pub(in crate::host) fn has_fingerprint(&self) -> bool {
        self.fingerprint.is_some()
    }

    pub(in crate::host) fn raw(&self) -> &DirectoryIdentity {
        &self.raw
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn fingerprint(directory: &File, metadata: &std::fs::Metadata) -> Option<Fingerprint> {
    let created = metadata
        .created()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    let (filesystem, filesystem_type) = filesystem(directory, metadata)?;
    Some(Fingerprint {
        boot: crate::model::current_boot_id().ok()?,
        filesystem,
        filesystem_type,
        created,
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn fingerprint(_: &File, _: &std::fs::Metadata) -> Option<Fingerprint> {
    None
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn statfs(directory: &File) -> Option<libc::statfs> {
    use std::{mem::MaybeUninit, os::fd::AsRawFd};

    let mut stats = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the descriptor is held open, and stats is writable.
    if unsafe { libc::fstatfs(directory.as_raw_fd(), stats.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: fstatfs initialized the struct on success.
    Some(unsafe { stats.assume_init() })
}

/// Evidence of the filesystem that a restart keeps, with its type.
#[cfg(target_os = "linux")]
fn filesystem(directory: &File, _: &std::fs::Metadata) -> Option<([i32; 2], u64)> {
    let stats = statfs(directory)?;
    // Btrfs includes the subvolume ID in its fsid. Ext4 uses its on-disk
    // UUID. Other filesystems can derive fsid from a volatile device number.
    if !matches!(
        stats.f_type,
        libc::BTRFS_SUPER_MAGIC | libc::EXT4_SUPER_MAGIC
    ) {
        return None;
    }
    // SAFETY: Linux fsid_t is two signed 32-bit words.
    let filesystem = unsafe { std::mem::transmute::<libc::fsid_t, [i32; 2]>(stats.f_fsid) };
    (filesystem != [0, 0]).then_some((filesystem, stats.f_type as u64))
}

/// The volume's UUID, whose halves fill both fields: macOS numbers a volume's
/// fsid and its filesystem's type anew, like the device, on each boot.
#[cfg(target_os = "macos")]
fn filesystem(directory: &File, metadata: &std::fs::Metadata) -> Option<([i32; 2], u64)> {
    use std::{
        ffi::CStr,
        os::unix::{ffi::OsStrExt, fs::MetadataExt},
    };

    #[repr(C)]
    struct VolumeUuid {
        length: u32,
        uuid: [u8; 16],
    }

    let stats = statfs(directory)?;
    // SAFETY: fstatfs ends the mount point's path with a NUL.
    let mount = unsafe { CStr::from_ptr(stats.f_mntonname.as_ptr()) };
    // Volume attributes are read at the volume's root. Another volume may be
    // mounted over that path by now.
    let root = Path::new(std::ffi::OsStr::from_bytes(mount.to_bytes()));
    if std::fs::symlink_metadata(root).ok()?.dev() != metadata.dev() {
        return None;
    }
    let mut wanted = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_UUID,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut found = VolumeUuid {
        length: 0,
        uuid: [0; 16],
    };
    // SAFETY: the path ends with a NUL, and both structs outlive the call,
    // which writes at most the size it is given.
    let result = unsafe {
        libc::getattrlist(
            mount.as_ptr(),
            (&raw mut wanted).cast(),
            (&raw mut found).cast(),
            size_of::<VolumeUuid>(),
            0,
        )
    };
    if result != 0 || found.length as usize != size_of::<VolumeUuid>() || found.uuid == [0; 16] {
        return None;
    }
    let [a, b, c, d, e, f, g, h, rest @ ..] = found.uuid;
    Some((
        [
            i32::from_be_bytes([a, b, c, d]),
            i32::from_be_bytes([e, f, g, h]),
        ],
        u64::from_be_bytes(rest),
    ))
}

pub(super) fn open(path: &Path) -> io::Result<Arc<File>> {
    working_directory::open(path)
        .map_err(|error| io::Error::other(format!("Automation target cannot be used: {error}")))
}

/// A directory that can't be opened or read.
fn unusable(error: impl std::fmt::Display) -> Refusal {
    (error.to_string(), StartProblem::Folder)
}

fn doubted(doubt: StartProblem) -> Refusal {
    (doubt.why_paused().to_owned(), doubt)
}

/// Opens an automation's folder to start it there. One that is gone is told in
/// the words its page has for that; anything else keeps its own reason, since
/// the folder may still be there.
fn open_to_start(path: &Path) -> Result<Arc<File>, Refusal> {
    open(path).map_err(|error| {
        if working_directory::is_gone(path) {
            doubted(StartProblem::Folder)
        } else {
            unusable(error)
        }
    })
}

pub(super) fn verify(path: &Path, expected: &Identity) -> Result<(Arc<File>, Identity), Refusal> {
    let directory = open_to_start(path)?;
    let actual = Identity::capture(&directory).map_err(unusable)?;
    match expected.doubt(&actual) {
        Some(doubt) => Err(doubted(doubt)),
        None => Ok((directory, actual)),
    }
}

/// A precheck request is issued on this boot with the verified descriptor's
/// exact identity. The helper must open that same directory before starting.
pub(super) fn reopen(path: &Path, expected: &DirectoryIdentity) -> Result<Arc<File>, Refusal> {
    let directory = open_to_start(path)?;
    let found = working_directory::identity(&directory).map_err(unusable)?;
    if found.device != expected.device || found.inode != expected.inode {
        return Err(doubted(StartProblem::FolderDifferent));
    }
    Ok(directory)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn same_path_replacement_and_symlink_do_not_inherit_directory_consent() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let path = root.join("worktree");
        std::fs::create_dir(&path).unwrap();
        let identity = Identity::capture(&open(&path).unwrap()).unwrap();
        let (held, _) = verify(&path, &identity).unwrap();
        std::fs::rename(&path, root.join("old")).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(
            verify(&path, &identity).unwrap_err(),
            doubted(StartProblem::FolderDifferent)
        );
        assert_eq!(held.metadata().unwrap().ino(), identity.raw.inode);
        std::fs::remove_dir(&path).unwrap();
        std::os::unix::fs::symlink(root.join("old"), &path).unwrap();
        let (_, problem) = verify(&path, &identity).unwrap_err();
        assert_eq!(problem, StartProblem::Folder, "nothing to confirm there");
    }

    #[test]
    fn only_a_folder_that_is_not_there_is_told_as_gone() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let parent = root.join("worktrees");
        let path = parent.join("worktree");
        std::fs::create_dir_all(&path).unwrap();
        let identity = Identity::capture(&open(&path).unwrap()).unwrap();
        let gone = doubted(StartProblem::Folder);
        let refusals = || {
            [
                verify(&path, &identity).unwrap_err(),
                reopen(&path, identity.raw()).unwrap_err(),
            ]
        };

        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root looks past the permissions.
        let refused = path.symlink_metadata().is_err().then(refusals);
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        for (why, problem) in refused.into_iter().flatten() {
            assert_eq!(problem, StartProblem::Folder);
            assert_ne!(why, gone.0);
            assert!(why.contains("Permission denied"), "{why}");
        }

        std::fs::remove_dir(&path).unwrap();
        assert_eq!(refusals(), [gone.clone(), gone.clone()]);
        std::fs::remove_dir(&parent).unwrap();
        assert_eq!(refusals(), [gone.clone(), gone.clone()]);

        // Neither a file in its way nor a link that leads nowhere says so.
        std::fs::write(&parent, "").unwrap();
        for (why, problem) in refusals() {
            assert_eq!(problem, StartProblem::Folder);
            assert_ne!(why, gone.0);
        }
        std::fs::remove_file(&parent).unwrap();
        std::os::unix::fs::symlink(root.join("nowhere"), &parent).unwrap();
        for (why, problem) in refusals() {
            assert_eq!(problem, StartProblem::Folder);
            assert!(why.contains("symbolic link"), "{why}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_volume_is_known_by_its_uuid() {
        let fixture = crate::fixture_tempdir().unwrap();
        let path = fixture.path().canonicalize().unwrap();
        let identity = Identity::capture(&open(&path).unwrap()).unwrap();
        assert!(identity.has_fingerprint());
    }

    /// What a restart does to a volume, without one: attached again after
    /// another, it gets another device number.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "attaches disk images; scripts/test-macos runs it"]
    fn a_reattached_volume_keeps_its_folder() {
        use std::ffi::OsStr;

        fn hdiutil(arguments: &[&OsStr]) {
            let status = std::process::Command::new("/usr/bin/hdiutil")
                .args(arguments)
                .status()
                .unwrap();
            assert!(status.success(), "hdiutil {arguments:?}");
        }
        struct Attached(std::path::PathBuf);
        impl Drop for Attached {
            fn drop(&mut self) {
                let _ = std::process::Command::new("/usr/bin/hdiutil")
                    .args(["detach", "-quiet", "-force"])
                    .arg(&self.0)
                    .status();
            }
        }
        let fixture = crate::fixture_tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let attach = |name: &str| {
            let mount = root.join(name);
            std::fs::create_dir_all(&mount).unwrap();
            hdiutil(&[
                "attach".as_ref(),
                "-quiet".as_ref(),
                "-nobrowse".as_ref(),
                "-mountpoint".as_ref(),
                mount.as_os_str(),
                root.join(format!("{name}.dmg")).as_os_str(),
            ]);
            Attached(mount)
        };
        for name in ["project", "other"] {
            hdiutil(&[
                "create".as_ref(),
                "-quiet".as_ref(),
                "-size".as_ref(),
                "40m".as_ref(),
                "-fs".as_ref(),
                "APFS".as_ref(),
                "-volname".as_ref(),
                name.as_ref(),
                root.join(format!("{name}.dmg")).as_os_str(),
            ]);
        }

        let project = attach("project");
        let folder = project.0.join("folder");
        std::fs::create_dir(&folder).unwrap();
        let mut saved = Identity::capture(&open(&folder).unwrap()).unwrap();
        assert!(saved.has_fingerprint());
        drop(project);
        let other = attach("other");
        let project = attach("project");

        let found = Identity::capture(&open(&folder).unwrap()).unwrap();
        assert_ne!(saved.raw.device, found.raw.device, "not renumbered");
        assert!(!saved.matches(&found), "one boot never renumbers a folder");
        saved.fingerprint.as_mut().unwrap().boot = BootId::new("previous");
        assert!(saved.matches(&found));

        std::fs::remove_dir(&folder).unwrap();
        std::fs::create_dir(&folder).unwrap();
        let mut replaced = Identity::capture(&open(&folder).unwrap()).unwrap();
        assert!(!saved.matches(&replaced));
        // Even one given the old folder's inode number.
        replaced.raw.inode = saved.raw.inode;
        assert!(!saved.matches(&replaced));
        drop((project, other));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_renumbered_target_passes_its_current_identity_to_the_precheck() {
        let fixture = crate::fixture_tempdir().unwrap();
        let path = fixture.path().canonicalize().unwrap();
        let directory = open(&path).unwrap();
        let actual = Identity::capture(&directory).unwrap();
        let mut saved = actual.clone();
        let Some(evidence) = saved.fingerprint.as_mut() else {
            // The decision is also tested without depending on the host
            // filesystem below.
            return;
        };
        evidence.boot = BootId::new("previous");
        saved.raw.device ^= 1;
        let (_, checked) = verify(&path, &saved).unwrap();
        assert_eq!(checked, actual);
        assert!(reopen(&path, saved.raw()).is_err());
        assert!(reopen(&path, checked.raw()).is_ok());
    }

    #[test]
    fn a_renumbered_device_needs_matching_cross_boot_filesystem_evidence() {
        let actual = Identity {
            raw: DirectoryIdentity {
                device: 8,
                inode: 256,
            },
            fingerprint: Some(Fingerprint {
                boot: BootId::new("current"),
                filesystem: [123, 456],
                filesystem_type: 1,
                created: std::time::Duration::ZERO,
            }),
        };
        let mut saved = actual.clone();
        saved.raw.device = 7;
        assert!(!saved.matches(&actual), "same-boot device mismatch");
        saved.fingerprint.as_mut().unwrap().boot = BootId::new("previous");
        assert!(saved.matches(&actual), "the device was renumbered");
        saved.fingerprint.as_mut().unwrap().filesystem[0] += 1;
        assert!(
            !saved.matches(&actual),
            "a different filesystem can reuse an inode"
        );
        saved.raw.device = actual.raw.device;
        assert!(
            !saved.matches(&actual),
            "a new boot can reuse the old device number"
        );
        let mut replacement = actual.clone();
        replacement.fingerprint.as_mut().unwrap().created = std::time::Duration::from_secs(1);
        assert!(
            !actual.matches(&replacement),
            "a recreated inode needs fresh consent"
        );
        let legacy: Identity = serde_json::from_str(r#"{"device":7,"inode":256}"#).unwrap();
        assert!(
            !legacy.matches(&actual),
            "legacy identity cannot prove a match"
        );
        assert!(Identity::from(actual.raw.clone()).matches(&actual));
    }

    #[test]
    fn a_directory_is_only_called_another_on_evidence_a_restart_keeps() {
        use StartProblem::{FolderDifferent as Different, FolderUnconfirmed as Unconfirmed};
        let raw = |device, inode| Identity::from(DirectoryIdentity { device, inode });
        let proved = |device, inode, boot: &str, created| Identity {
            fingerprint: Some(Fingerprint {
                boot: BootId::new(boot),
                filesystem: [123, 456],
                filesystem_type: 1,
                created: std::time::Duration::from_secs(created),
            }),
            ..raw(device, inode)
        };
        let now = proved(8, 256, "now", 1);
        for (saved, found, doubt, why) in [
            (raw(8, 256), &now, None, "saved before, not renumbered"),
            (raw(7, 256), &now, Some(Unconfirmed), "only renumbered"),
            (raw(8, 257), &now, Some(Different), "replaced"),
            (raw(7, 257), &now, Some(Different), "replaced, renumbered"),
            (proved(7, 256, "before", 1), &now, None, "proved the same"),
            (
                proved(8, 256, "before", 2),
                &now,
                Some(Different),
                "made anew under the old number",
            ),
            (
                proved(7, 256, "now", 1),
                &now,
                Some(Unconfirmed),
                "renumbered without a restart",
            ),
            (
                proved(8, 256, "before", 1),
                &raw(8, 256),
                Some(Unconfirmed),
                "the evidence is gone",
            ),
            (raw(7, 257), &raw(8, 256), Some(Unconfirmed), "all volatile"),
            (raw(8, 257), &raw(8, 256), Some(Different), "same mount"),
        ] {
            assert_eq!(saved.doubt(found), doubt, "{why}");
        }
    }
}
