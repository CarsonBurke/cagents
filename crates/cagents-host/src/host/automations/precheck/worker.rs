//! One bounded, private precheck owner. The supervisor has no runtime or waiter
//! threads; only it reaps descendants. A second helper runs the existing bounded
//! executor, whose waiter threads must never race the supervisor's PID checks.

use std::{
    ffi::CStr,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd},
        unix::{
            fs::{MetadataExt, OpenOptionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use rustix::fs as rfs;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::Outcome;
use crate::{
    automations::{FiringState, MAX_PRECHECK_SECONDS, Precheck},
    daemon::current_uid,
    fs_safety,
    process::{CancellationToken, SystemProcessExecutor},
};

const SUPERVISOR: &str = "--automation-precheck-supervisor";
const EXECUTOR: &str = "--automation-precheck-executor";
/// Names the run to every process of its first command, so that they are found
/// once the supervisor is gone.
const FIRST_COMMAND_ENV: &str = "CAGENTS_FIRST_COMMAND_OF";
const MAX_RECORD: u64 = 128 * 1024;
const CLEANUP_WINDOW: Duration = Duration::from_secs(2);
const RETIREMENT_VERSION: u32 = 1;
const MAX_RETIREMENT_RECORD: u64 = 1024;
const NOT_STARTED: &str = "The first command could not be started";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Retirement {
    version: u32,
    firing: Uuid,
    revision: u64,
    device: u64,
    inode: u64,
}

/// A launch that spawned no helper. `nothing_created` means this firing left no
/// private files, so there is never anything to retire; the error alone does
/// not establish that, because a partial directory may survive a failed launch.
#[derive(Debug)]
pub struct LaunchError {
    pub error: io::Error,
    pub nothing_created: bool,
}

fn retirement_name(firing: Uuid) -> String {
    format!("{firing}.retired")
}

pub(in crate::host::automations) fn is_retirement_staging_name(name: &str) -> bool {
    name.strip_prefix('.')
        .and_then(|name| name.split_once(".retired-"))
        .is_some_and(|(firing, stage)| {
            [firing, stage].into_iter().all(|part| {
                Uuid::parse_str(part).is_ok_and(|id| id.hyphenated().to_string() == part)
            })
        })
}

/// Open the exact directory the lazy census will enumerate and clean.
pub(in crate::host::automations) fn open_precheck_census(root: &Path) -> io::Result<rfs::Dir> {
    let absolute = std::path::absolute(root)?;
    // The same sealed Darwin system links permitted for local state stores
    // can lead to the precheck root. The resolver refuses any other symlink.
    let path = crate::secure_file::sqlite_path(&absolute);
    let search = rfs::OFlags::from_bits_retain(fs_safety::DIRECTORY_HANDLE.cast_unsigned())
        | rfs::OFlags::NOFOLLOW
        | rfs::OFlags::CLOEXEC;
    let mut directory = rfs::open("/", search, rfs::Mode::empty())?;
    // Follow actual directory components, including a configured path's `..`,
    // without looking up an ancestor by name again after opening it.
    for component in path.components().skip(1) {
        directory = rfs::openat(
            &directory,
            component.as_os_str(),
            search,
            rfs::Mode::empty(),
        )?;
    }
    let read = rfs::OFlags::RDONLY | rfs::OFlags::DIRECTORY | rfs::OFlags::CLOEXEC;
    let directory = rfs::openat(directory, ".", read, rfs::Mode::empty())?;
    Ok(rfs::Dir::new(directory)?)
}

/// The broker holds its workers lock while removing an abandoned stage,
/// just as it does when publishing a retirement receipt.
pub(in crate::host::automations) fn reclaim_retirement_staging(
    root: impl AsFd,
    name: &CStr,
    inode: u64,
) -> io::Result<()> {
    if !name.to_str().is_ok_and(is_retirement_staging_name) {
        return Ok(());
    }
    let directory = rfs::fstat(&root)?;
    if directory.st_uid != current_uid() || directory.st_mode & 0o077 != 0 {
        return Err(io::Error::other("Precheck retirement root is not private"));
    }

    let is_candidate = |stat: rfs::Stat| {
        rfs::FileType::from_raw_mode(stat.st_mode) == rfs::FileType::RegularFile
            && stat.st_uid == current_uid()
            && stat.st_mode & 0o077 == 0
            && stat.st_nlink == 1
            && u64::try_from(stat.st_size).is_ok_and(|size| size <= MAX_RETIREMENT_RECORD)
            && (stat.st_dev, stat.st_ino) == (directory.st_dev, inode)
    };
    let stat_named = || rfs::statat(&root, name, rfs::AtFlags::SYMLINK_NOFOLLOW);
    if !is_candidate(stat_named()?) {
        return Ok(());
    }
    let flags = rfs::OFlags::NOFOLLOW | rfs::OFlags::CLOEXEC | rfs::OFlags::NONBLOCK;
    #[cfg(target_os = "linux")]
    let flags = flags | rfs::OFlags::PATH;
    #[cfg(target_os = "macos")]
    let flags = flags | rfs::OFlags::RDONLY;
    let file = rfs::openat(&root, name, flags, rfs::Mode::empty())?;
    if !is_candidate(rfs::fstat(&file)?) || !is_candidate(stat_named()?) {
        return Ok(());
    }
    rfs::unlinkat(&root, name, rfs::AtFlags::empty())?;
    Ok(rfs::fsync(&root)?)
}

fn read_retirement(root: &Path, firing: Uuid) -> io::Result<Option<(Retirement, File)>> {
    crate::secure_file::reject_symlink_components(root)?;
    crate::secure_file::validate_owned_directory(root)?;
    if root.metadata()?.mode() & 0o077 != 0 {
        return Err(io::Error::other("Precheck retirement root is not private"));
    }
    let mut file = match private_file(&root.join(retirement_name(firing))) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if file.metadata()?.len() > MAX_RETIREMENT_RECORD {
        return Err(io::Error::other(
            "Precheck retirement record exceeds its limit",
        ));
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_RETIREMENT_RECORD + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_RETIREMENT_RECORD as usize {
        return Err(io::Error::other(
            "Precheck retirement record exceeds its limit",
        ));
    }
    let record: Retirement = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if record.version != RETIREMENT_VERSION || record.firing != firing {
        return Err(io::Error::other(
            "Precheck retirement identity does not match",
        ));
    }
    Ok(Some((record, file)))
}

#[derive(Debug, Serialize, Deserialize)]
pub(in crate::host::automations) struct Request {
    pub firing: Uuid,
    pub revision: u64,
    pub directory: PathBuf,
    pub target_identity: crate::automations::DirectoryIdentity,
    pub precheck: Precheck,
}

#[derive(Debug, Serialize, Deserialize)]
struct Started {
    firing: Uuid,
    revision: u64,
    boot: crate::model::BootId,
    pid: u32,
    start: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct Receipt {
    firing: Uuid,
    revision: u64,
    outcome: Outcome,
}

pub(in crate::host::automations) enum Status {
    /// No precheck helper was ever spawned for this firing: there is no lease
    /// (and no evidence a real owner started), or only a legacy synthetic
    /// unknown-start record from an earlier daemon.
    NotLaunched,
    Running,
    Complete(Outcome),
    /// The owner ended after recording its start and without a receipt, which
    /// cannot prove that descendants died. Another kernel boot settles it.
    CleanupUnconfirmed,
}

pub(in crate::host::automations) struct Worker {
    directory: PathBuf,
    firing: Uuid,
    revision: u64,
    child: Option<Child>,
    retirement: Option<Retirement>,
    retirement_unlinked: bool,
}

impl Worker {
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn retirement_is_unlinked(&self) -> bool {
        self.retirement_unlinked
    }

    pub fn retirement_revision(root: &Path, firing: Uuid) -> io::Result<Option<u64>> {
        read_retirement(root, firing).map(|record| record.map(|(record, _)| record.revision))
    }

    fn original_directory(&self) -> io::Result<Option<fs::Metadata>> {
        match self.directory.symlink_metadata() {
            Ok(metadata) if metadata.is_dir() => Ok(Some(metadata)),
            Ok(_) => Err(io::Error::other(
                "Precheck retirement directory was replaced",
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn launch(root: &Path, request: &Request) -> Result<Self, LaunchError> {
        let unclaimed = |error| LaunchError {
            error,
            nothing_created: true,
        };
        let held = |error| LaunchError {
            error,
            nothing_created: false,
        };
        validate_request(request).map_err(unclaimed)?;
        crate::secure_file::prepare_private_directory(root).map_err(unclaimed)?;
        match root
            .join(retirement_name(request.firing))
            .symlink_metadata()
        {
            Ok(_) => {
                return Err(held(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "This precheck still has durable retirement custody",
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(held(error)),
        }
        let directory = root.join(request.firing.to_string());
        // Never reuse a firing's files, even if a previous launch died before
        // its first receipt. Retrying an arbitrary precheck could charge twice.
        std::os::unix::fs::DirBuilderExt::mode(&mut fs::DirBuilder::new(), 0o700)
            .create(&directory)
            .map_err(|error| LaunchError {
                nothing_created: error.kind() != io::ErrorKind::AlreadyExists,
                error,
            })?;
        let (lease, mut command) = match Self::prepare_launch(root, &directory, request) {
            Ok(prepared) => prepared,
            Err(error) => {
                // This call made the directory and no helper exists yet, so
                // only a durable removal leaves nothing that needs retiring.
                let nothing_created = fs::remove_dir_all(&directory)
                    .and_then(|()| File::open(root)?.sync_all())
                    .is_ok();
                return Err(LaunchError {
                    error,
                    nothing_created,
                });
            }
        };
        let child = match command.spawn() {
            Ok(child) => {
                // Only a successfully exec'd supervisor receives custody.
                // Failure paths retain scoped ownership and unlock on return.
                drop(lease.into_file());
                Some(child)
            }
            Err(error) => {
                // spawn reports exec failure before any helper could launch
                // the user's command. This is a proved safe terminal result.
                create_record(
                    &directory,
                    "receipt",
                    &Receipt {
                        firing: request.firing,
                        revision: request.revision,
                        outcome: failed(format!("Precheck helper could not start: {error}")),
                    },
                )
                .map_err(held)?;
                drop(lease);
                None
            }
        };
        Ok(Self {
            directory,
            firing: request.firing,
            revision: request.revision,
            child,
            retirement: None,
            retirement_unlinked: false,
        })
    }

    /// Everything before spawn: failure here proves no helper can exist.
    fn prepare_launch(
        root: &Path,
        directory: &Path,
        request: &Request,
    ) -> io::Result<(crate::instance::OwnedLock, Command)> {
        #[cfg(not(test))]
        let executable = crate::process::current_executable()?;
        #[cfg(test)]
        let executable = test_helper_executable()?;
        create_record(directory, "request", request)?;
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(directory.join("lease"))?;
        let lease = crate::instance::owned_file_lock(lease, libc::LOCK_EX | libc::LOCK_NB)?;
        lease.sync_all()?;
        File::open(directory)?.sync_all()?;
        File::open(root)?.sync_all()?;
        let fd = lease.as_raw_fd();
        let mut command = Command::new(executable);
        command
            .args([SUPERVISOR])
            .arg(directory)
            .arg(fd.to_string())
            .env_remove(crate::agent_execution::AUTHORITY_ENV)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // The supervisor and executor exec before launching the user's shell;
        // neither can recover the daemon's process-local saved limit afterward.
        crate::descriptor_limit::inherit(&mut command);
        unsafe {
            command.pre_exec(move || {
                // The dedicated owner keeps this lease across exec. It marks
                // it CLOEXEC again before creating its executor or shell.
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok((lease, command))
    }

    pub fn recover(root: &Path, firing: Uuid, revision: u64) -> Self {
        Self {
            directory: root.join(firing.to_string()),
            firing,
            revision,
            child: None,
            retirement: None,
            retirement_unlinked: false,
        }
    }

    pub fn cancel(&self) -> io::Result<()> {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(self.directory.join("cancel"))
        {
            Ok(file) => {
                file.sync_all()?;
                File::open(&self.directory)?.sync_all()
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error),
        }
    }

    #[cfg(test)]
    pub fn owns_child_for_test(&self) -> bool {
        self.child.is_some()
    }

    pub fn reaped(&mut self) -> io::Result<bool> {
        if let Some(child) = &mut self.child
            && child.try_wait()?.is_some()
        {
            self.child.take();
        }
        Ok(self.child.is_none())
    }

    /// The caller has proved in SQLite that this exact firing released its
    /// slot. Its durable result now replaces the on-disk receipt. Never remove
    /// an owner's directory while its process or inherited lease is live.
    pub fn retire(&mut self) -> io::Result<bool> {
        if !self.reaped()? {
            return Ok(false);
        }
        let root = self
            .directory
            .parent()
            .ok_or_else(|| io::Error::other("Precheck retirement has no owning root"))?;
        let retirement = read_retirement(root, self.firing)?;
        if retirement.as_ref().is_some_and(|(record, _)| {
            record.revision != self.revision
                || self
                    .retirement
                    .as_ref()
                    .is_some_and(|expected| expected != record)
        }) {
            return Err(io::Error::other(
                "Precheck retirement revision does not match",
            ));
        }
        let directory_identity = self.original_directory()?;
        if directory_identity.is_none() {
            if retirement.is_none() && self.retirement_unlinked {
                // This exact live owner already unlinked its receipt after
                // ACK; only the failed final parent fsync remains to retry.
                File::open(root)?.sync_all()?;
                return Ok(true);
            }
            let Some((record, file)) = retirement else {
                return Err(io::Error::other(
                    "Missing precheck directory has no retirement proof",
                ));
            };
            file.sync_all()?;
            File::open(root)?.sync_all()?;
            self.retirement = Some(record);
            return Ok(true);
        }
        crate::secure_file::reject_symlink_components(&self.directory)?;
        crate::secure_file::validate_owned_directory(&self.directory)?;
        let identity = directory_identity.expect("original directory was checked");
        if identity.mode() & 0o077 != 0 {
            return Err(io::Error::other(
                "Precheck retirement directory is not private",
            ));
        }
        if retirement.as_ref().is_some_and(|(record, _)| {
            (record.device, record.inode) != (identity.dev(), identity.ino())
        }) {
            return Err(io::Error::other(
                "Precheck retirement directory was replaced",
            ));
        }
        let lease = match private_file(&self.directory.join("lease")) {
            Ok(lease) => Some(lease),
            Err(error) if error.kind() == io::ErrorKind::NotFound && retirement.is_some() => None,
            Err(error) => return Err(error),
        };
        let lease = match lease
            .map(|lease| crate::instance::owned_file_lock(lease, libc::LOCK_EX | libc::LOCK_NB))
            .transpose()
        {
            Ok(lease) => lease,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) => return Err(error),
        };
        // Only our bounded, flat proof files are reclaimable. An unexpected
        // directory or symlink is never traversed as part of housekeeping.
        let entries = fs::read_dir(&self.directory)?
            .take(9)
            .collect::<io::Result<Vec<_>>>()?;
        if entries.len() > 8 {
            return Err(io::Error::other("Unexpected precheck file count"));
        }
        for entry in &entries {
            let name = entry.file_name();
            let name = name
                .to_str()
                .ok_or_else(|| io::Error::other("Unexpected precheck file"))?;
            let known = matches!(name, "request" | "started" | "receipt" | "cancel" | "lease")
                || [".request-", ".started-", ".receipt-", ".lease-"]
                    .iter()
                    .any(|prefix| {
                        name.strip_prefix(prefix)
                            .is_some_and(|suffix| Uuid::parse_str(suffix).is_ok())
                    });
            if !known {
                return Err(io::Error::other("Unexpected precheck file"));
            }
            private_file(&entry.path())?;
        }
        let expected = Retirement {
            version: RETIREMENT_VERSION,
            firing: self.firing,
            revision: self.revision,
            device: identity.dev(),
            inode: identity.ino(),
        };
        if retirement.is_none() {
            create_record(root, &retirement_name(self.firing), &expected)?;
        }
        // Publication may previously have reached rename but failed parent
        // fsync. Validate and sync that same receipt before any proof unlink.
        let (record, file) = read_retirement(root, self.firing)?
            .ok_or_else(|| io::Error::other("Precheck retirement proof disappeared"))?;
        if record != expected {
            return Err(io::Error::other(
                "Precheck retirement identity does not match",
            ));
        }
        file.sync_all()?;
        File::open(root)?.sync_all()?;
        let current = self.directory.symlink_metadata()?;
        if !current.is_dir() || (current.dev(), current.ino()) != (identity.dev(), identity.ino()) {
            return Err(io::Error::other(
                "Precheck retirement directory was replaced",
            ));
        }
        for entry in entries {
            if entry.file_name() != "lease" {
                fs::remove_file(entry.path())?;
            }
        }
        if lease.is_some() {
            fs::remove_file(self.directory.join("lease"))?;
        }
        fs::remove_dir(&self.directory)?;
        if let Some(parent) = self.directory.parent() {
            File::open(parent)?.sync_all()?;
        }
        self.retirement = Some(expected);
        Ok(true)
    }

    /// Only after the database ACK committed (or its firing was already
    /// compacted). Absence alone never authorizes producing that ACK.
    pub fn forget_retirement(&mut self) -> io::Result<()> {
        if !self.reaped()? || self.original_directory()?.is_some() {
            return Err(io::Error::other("Precheck retirement is not complete"));
        }
        let root = self
            .directory
            .parent()
            .ok_or_else(|| io::Error::other("Precheck retirement has no owning root"))?;
        let expected = self
            .retirement
            .as_ref()
            .ok_or_else(|| io::Error::other("Precheck retirement has no verified receipt"))?;
        let Some((record, file)) = read_retirement(root, self.firing)? else {
            // A prior unlink may have succeeded before its parent fsync failed.
            return File::open(root)?.sync_all();
        };
        if record.revision != self.revision || &record != expected {
            return Err(io::Error::other(
                "Precheck retirement revision does not match",
            ));
        }
        let held = file.metadata()?;
        let path = root.join(retirement_name(self.firing));
        let named = path.symlink_metadata()?;
        if (held.dev(), held.ino()) != (named.dev(), named.ino()) {
            return Err(io::Error::other("Precheck retirement proof was replaced"));
        }
        fs::remove_file(path)?;
        self.retirement_unlinked = true;
        File::open(root)?.sync_all()
    }

    fn ensure_no_retirement(&self) -> io::Result<&Path> {
        let root = self
            .directory
            .parent()
            .ok_or_else(|| io::Error::other("Precheck directory has no owning root"))?;
        if !validate_root_if_present(root)? {
            return Ok(root);
        }
        match root.join(retirement_name(self.firing)).symlink_metadata() {
            Ok(_) => Err(io::Error::other(
                "Precheck already has a durable retirement record",
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(root),
            Err(error) => Err(error),
        }
    }

    fn validate_unlaunched_directory(&self) -> io::Result<Option<fs::Metadata>> {
        let root = self
            .directory
            .parent()
            .ok_or_else(|| io::Error::other("Precheck directory has no owning root"))?;
        if !validate_root_if_present(root)? {
            return Ok(None);
        }
        let metadata = match self.directory.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Precheck directory is not a real directory",
            ));
        }
        if metadata.uid() != current_uid() || metadata.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Precheck directory is not private",
            ));
        }
        Ok(Some(metadata))
    }

    fn validate_unlaunched_entries(&self, allow_lease: bool) -> io::Result<()> {
        let entries = fs::read_dir(&self.directory)?
            .take(9)
            .collect::<io::Result<Vec<_>>>()?;
        if entries.len() > 8 {
            return Err(io::Error::other("Unexpected precheck file count"));
        }
        for entry in &entries {
            let name = entry.file_name();
            let name = name
                .to_str()
                .ok_or_else(|| io::Error::other("Unexpected precheck file"))?;
            let path = entry.path();
            private_file(&path)?;
            match name {
                "started" => {
                    if !is_synthetic_unknown_start(&path, self.firing, self.revision)? {
                        return Err(io::Error::other(
                            "Precheck start proof indicates an owner started",
                        ));
                    }
                }
                name if (allow_lease && name == "lease")
                    || name == "request"
                    || is_unlaunched_staging_name(name) => {}
                _ => return Err(io::Error::other("Unexpected precheck file")),
            }
        }
        Ok(())
    }

    fn inspect_unlaunched_without_lease(&self) -> io::Result<Status> {
        if self.validate_unlaunched_directory()?.is_none() {
            return Ok(Status::NotLaunched);
        }
        self.validate_unlaunched_entries(false)?;
        Ok(Status::NotLaunched)
    }

    fn is_legacy_synthetic_unknown_start(
        &self,
        locked_lease: &mut crate::instance::OwnedLock,
    ) -> io::Result<bool> {
        if self.child.is_some() {
            return Ok(false);
        }
        if !is_synthetic_lease_bytes(locked_lease)? {
            return Ok(false);
        }
        if self.validate_unlaunched_directory()?.is_none() {
            return Err(io::Error::other("Precheck directory disappeared"));
        }
        self.validate_unlaunched_entries(true)?;
        Ok(true)
    }

    /// Removes files left by a launch that never spawned a helper (or a legacy
    /// synthetic unknown-start record), after re-proving that no helper or
    /// retirement custody exists.
    pub fn discard_unlaunched(&self) -> io::Result<()> {
        if self.child.is_some() {
            return Err(io::Error::other(
                "Cannot discard precheck files while an owner process is tracked",
            ));
        }
        let root = self.ensure_no_retirement()?;
        let Some(identity) = self.validate_unlaunched_directory()? else {
            return Ok(());
        };
        let entries = fs::read_dir(&self.directory)?
            .take(9)
            .collect::<io::Result<Vec<_>>>()?;
        if entries.len() > 8 {
            return Err(io::Error::other("Unexpected precheck file count"));
        }
        let mut has_lease = false;
        let mut has_synthetic_started = false;
        let mut other_paths = Vec::new();
        for entry in &entries {
            let name = entry.file_name();
            let name = name
                .to_str()
                .ok_or_else(|| io::Error::other("Unexpected precheck file"))?;
            let path = entry.path();
            private_file(&path)?;
            match name {
                "lease" => has_lease = true,
                "started" => {
                    if !is_synthetic_unknown_start(&path, self.firing, self.revision)? {
                        return Err(io::Error::other(
                            "Precheck has a real start record and cannot be discarded",
                        ));
                    }
                    has_synthetic_started = true;
                }
                name if name == "request" || is_unlaunched_staging_name(name) => {
                    other_paths.push(path);
                }
                _ => return Err(io::Error::other("Unexpected precheck file")),
            }
        }
        let lease_lock = if has_lease {
            if !has_synthetic_started {
                return Err(io::Error::other(
                    "Precheck lease exists without a legacy synthetic start record",
                ));
            }
            let lease_path = self.directory.join("lease");
            let lease = private_file(&lease_path)?;
            let mut locked =
                crate::instance::owned_file_lock(lease, libc::LOCK_EX | libc::LOCK_NB)?;
            let held = locked.metadata()?;
            let named = lease_path.symlink_metadata()?;
            if (held.dev(), held.ino()) != (named.dev(), named.ino()) {
                return Err(io::Error::other("Precheck lease was replaced"));
            }
            if !is_synthetic_lease_bytes(&mut locked)? {
                return Err(io::Error::other(
                    "Precheck lease is not a legacy synthetic record",
                ));
            }
            Some(locked)
        } else {
            None
        };
        let current = self.directory.symlink_metadata()?;
        if !current.is_dir() || (current.dev(), current.ino()) != (identity.dev(), identity.ino()) {
            return Err(io::Error::other("Precheck directory was replaced"));
        }
        // Crash-safe unlink order: durably remove the synthetic lease first so
        // any crash or power loss before directory removal leaves a state
        // `status()` still proves `NotLaunched` rather than a bare lease
        // without `started`.
        if let Some(locked) = lease_lock {
            fs::remove_file(self.directory.join("lease"))?;
            drop(locked);
            File::open(&self.directory)?.sync_all()?;
        }
        if has_synthetic_started {
            fs::remove_file(self.directory.join("started"))?;
        }
        for path in other_paths {
            fs::remove_file(path)?;
        }
        fs::remove_dir(&self.directory)?;
        File::open(root)?.sync_all()
    }

    pub fn status(&mut self) -> io::Result<Status> {
        self.reaped()?;
        self.ensure_no_retirement()?;
        match read_record::<Receipt>(&self.directory.join("receipt")) {
            Ok(receipt) => {
                if receipt.firing != self.firing || receipt.revision != self.revision {
                    return Err(io::Error::other(
                        "Precheck receipt belongs to another firing",
                    ));
                }
                return Ok(Status::Complete(receipt.outcome));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let lease = match private_file(&self.directory.join("lease")) {
            Ok(lease) => lease,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if self.child.is_some() {
                    return Err(io::Error::other(
                        "Precheck lease disappeared while owner process is tracked",
                    ));
                }
                return self.inspect_unlaunched_without_lease();
            }
            Err(error) => return Err(error),
        };
        match crate::instance::owned_file_lock(lease, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(mut locked_lease) => {
                // The owner can publish between the first read and releasing its
                // lease. Check again while excluding a still-starting owner.
                match read_record::<Receipt>(&self.directory.join("receipt")) {
                    Ok(receipt) => {
                        if receipt.firing != self.firing || receipt.revision != self.revision {
                            return Err(io::Error::other(
                                "Precheck receipt belongs to another firing",
                            ));
                        }
                        return Ok(Status::Complete(receipt.outcome));
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
                let started = match read_record::<Started>(&self.directory.join("started")) {
                    Ok(started) => started,
                    // The lease passes from the daemon to the owner without a
                    // gap, and the owner saves its start before it launches the
                    // command. So nothing ran, and nothing will.
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        return Ok(Status::Complete(failed(NOT_STARTED.into())));
                    }
                    Err(error) => return Err(error),
                };
                if started.firing != self.firing || started.revision != self.revision {
                    return Err(io::Error::other(
                        "Precheck start proof belongs to another firing",
                    ));
                }
                if started.pid == 0
                    && started.start == 0
                    && self.is_legacy_synthetic_unknown_start(&mut locked_lease)?
                {
                    return Ok(Status::NotLaunched);
                }
                if started.boot != crate::daemon::read_boot_id().map_err(io::Error::other)? {
                    // A different kernel boot proves old descendants extinct,
                    // but says nothing about command effects before shutdown.
                    return Ok(Status::Complete(Outcome::Stopped {
                        state: FiringState::Interrupted,
                        skip: None,
                        diagnostic: "The system restarted before the precheck result was recorded; its effects are uncertain and it was not repeated".into(),
                    }));
                }
                Ok(Status::CleanupUnconfirmed)
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(Status::Running),
            Err(error) => Err(error),
        }
    }
}

/// Whether a process of the first command of `firing` is seen on this computer,
/// by [what its executor was given](FIRST_COMMAND_ENV). A release that didn't
/// give it that, or one that runs as somebody else, leaves none to see.
pub(in crate::host::automations) fn still_runs(firing: Uuid) -> bool {
    let named = format!("{FIRST_COMMAND_ENV}={firing}");
    let Ok(processes) = fs::read_dir("/proc") else {
        return false;
    };
    processes
        .flatten()
        .filter(|process| {
            let name = process.file_name();
            name.as_encoded_bytes().iter().all(u8::is_ascii_digit)
        })
        .filter_map(|process| fs::read(process.path().join("environ")).ok())
        .any(|environment| {
            environment
                .split(|byte| *byte == 0)
                .any(|entry| entry == named.as_bytes())
        })
}

/// Called by cagentsd before logging, runtimes or any background thread exists.
pub(crate) fn entry() -> Option<Result<(), String>> {
    let mut args = std::env::args_os().skip(1);
    let mode = args.next()?;
    if mode != SUPERVISOR && mode != EXECUTOR {
        return None;
    }
    Some((|| {
        let directory = PathBuf::from(args.next().ok_or("Missing precheck directory")?);
        crate::secure_file::reject_symlink_components(&directory).map_err(|e| e.to_string())?;
        crate::secure_file::validate_owned_directory(&directory).map_err(|e| e.to_string())?;
        if fs::metadata(&directory).map_err(|e| e.to_string())?.mode() & 0o077 != 0 {
            return Err("Precheck directory is not private".into());
        }
        let request: Request =
            read_record(&directory.join("request")).map_err(|e| e.to_string())?;
        validate_request(&request).map_err(|e| e.to_string())?;
        if directory.file_name().and_then(|s| s.to_str())
            != Some(request.firing.to_string().as_str())
        {
            return Err("Precheck directory does not match its firing".into());
        }
        if mode == EXECUTOR {
            if args.next().is_some() {
                return Err("Unexpected precheck arguments".into());
            }
            let outcome = (|| -> io::Result<Outcome> {
                let held_directory = crate::host::automations::target::reopen(
                    &request.directory,
                    &request.target_identity,
                )
                .map_err(|(why, _)| io::Error::other(why))?;
                // This dedicated helper has no other threads and executes one
                // command. Retain the exact checked object through shell spawn;
                // replacing the old pathname cannot redirect the authorized work.
                if unsafe { libc::fchdir(held_directory.as_raw_fd()) } != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(super::run(
                    &SystemProcessExecutor,
                    &request.precheck,
                    Path::new("."),
                    &CancellationToken::default(),
                ))
            })()
            .unwrap_or_else(|error| {
                failed(format!(
                    "Precheck target could not be opened safely: {error}"
                ))
            });
            serde_json::to_writer(io::stdout().lock(), &outcome).map_err(|e| e.to_string())
        } else {
            let fd = args
                .next()
                .and_then(|value| value.to_str().and_then(|s| s.parse::<i32>().ok()))
                .filter(|fd| *fd >= 3)
                .ok_or("Missing precheck owner lease")?;
            if args.next().is_some() {
                return Err("Unexpected precheck arguments".into());
            }
            // SAFETY: this exact inherited descriptor is transferred to this
            // owner by launch; metadata is verified before using its authority.
            let lease = unsafe { File::from_raw_fd(fd) };
            let expected = private_file(&directory.join("lease"))
                .map_err(|e| e.to_string())?
                .metadata()
                .map_err(|e| e.to_string())?;
            let actual = lease.metadata().map_err(|e| e.to_string())?;
            if actual.dev() != expected.dev() || actual.ino() != expected.ino() {
                return Err("Invalid precheck lease descriptor".into());
            }
            if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err("Precheck already has another owner".into());
            }
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error().to_string());
            }
            supervisor(&directory, &request, lease).map_err(|e| e.to_string())
        }
    })())
}

/// Everything the supervisor needs before it may launch the command, ending
/// with the durable record that it is about to. Returns what to launch.
fn prepare_supervision(directory: &Path, request: &Request) -> io::Result<PathBuf> {
    // SIG_IGN survives exec and automatically reaps children. That would
    // invalidate the unreaped-PID invariant used by OwnedChildren, so restore
    // normal waitable children before this dedicated owner launches anything.
    if unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) } == libc::SIG_ERR {
        return Err(io::Error::last_os_error());
    }
    // The receipt claims the executor's whole tree is gone, which only a
    // subreaper can prove. Darwin has none, so there a precheck fails here,
    // before it records a start or runs anything, rather than leave orphans
    // it could not account for.
    crate::process::become_subreaper().map_err(|error| {
        if cfg!(target_os = "macos") {
            io::Error::other("cagents can't run one on macOS yet")
        } else {
            error
        }
    })?;
    let pid = std::process::id();
    let stat = fs::read(format!("/proc/{pid}/stat"))?;
    let (_, start) = crate::model::agent_recovery::process_identity(&stat)
        .ok_or_else(|| io::Error::other("Invalid precheck process identity"))?;
    let executable = crate::process::current_executable()?;
    create_record(
        directory,
        "started",
        &Started {
            firing: request.firing,
            revision: request.revision,
            boot: crate::daemon::read_boot_id().map_err(io::Error::other)?,
            pid,
            start,
        },
    )?;
    Ok(executable)
}

fn supervisor(directory: &Path, request: &Request, _lease: File) -> io::Result<()> {
    let executable = match prepare_supervision(directory, request) {
        Ok(executable) => executable,
        Err(error) => {
            // The command wasn't launched, and this owner never will.
            return create_record(
                directory,
                "receipt",
                &Receipt {
                    firing: request.firing,
                    revision: request.revision,
                    outcome: failed(format!("{NOT_STARTED}: {error}")),
                },
            );
        }
    };
    let mut command = Command::new(executable);
    command
        .arg(EXECUTOR)
        .arg(directory)
        .env(FIRST_COMMAND_ENV, request.firing.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return create_record(
                directory,
                "receipt",
                &Receipt {
                    firing: request.firing,
                    revision: request.revision,
                    outcome: failed(format!("Precheck executor could not start: {error}")),
                },
            );
        }
    };
    let mut output = child.stdout.take().expect("piped executor output");
    let mut children = crate::daemon::owned_children::OwnedChildren::new(child);
    let result = (|| -> io::Result<Outcome> {
        if unsafe { libc::fcntl(output.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let deadline = Instant::now()
            + Duration::from_secs(u64::from(request.precheck.timeout_seconds))
            + Duration::from_secs(2);
        let mut bytes = Vec::new();
        let outcome = loop {
            if directory.join("cancel").try_exists()? {
                break Outcome::Stopped {
                    state: FiringState::Cancelled,
                    skip: None,
                    diagnostic: "Precheck cancelled".into(),
                };
            }
            if Instant::now() >= deadline {
                break failed("Precheck exceeded its deadline".into());
            }
            let mut buffer = [0u8; 4096];
            match output.read(&mut buffer) {
                Ok(0) => {
                    break serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                        failed("Precheck executor ended without a valid result".into())
                    });
                }
                Ok(length) => {
                    if bytes.len() + length > MAX_RECORD as usize {
                        break failed("Precheck result exceeded its limit".into());
                    }
                    bytes.extend_from_slice(&buffer[..length]);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => break failed(format!("Could not read precheck result: {error}")),
            }
        };
        Ok(outcome)
    })();
    let mut outcome =
        result.unwrap_or_else(|error| failed(format!("Precheck supervision failed: {error}")));
    // This helper has no waiter threads and retains the unreaped group leader.
    // The shared owner also finds descendants that created another session.
    loop {
        match children.terminate(CLEANUP_WINDOW) {
            Ok(true) => break,
            Ok(false) | Err(_) => {
                outcome = failed("Precheck cleanup exceeded its deadline; all descendants were subsequently stopped".into());
                // Do not publish a receipt or drop ownership on uncertainty.
                // The daemon remains blocked until this owner proves ECHILD.
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    create_record(
        directory,
        "receipt",
        &Receipt {
            firing: request.firing,
            revision: request.revision,
            outcome,
        },
    )
}

#[cfg(test)]
fn test_helper_executable() -> io::Result<PathBuf> {
    let path = PathBuf::from(
        std::env::var_os("CAGENTS_TEST_RETAINED_ACTOR_HELPER").ok_or_else(|| {
            io::Error::other("Precheck Worker tests require the same-head cagentsd helper; `test-lib host` has it built for the tests that STARTS_DAEMON in scripts/test-lib lists")
        })?,
    );
    let metadata = path.metadata()?;
    if !path.is_absolute() || !metadata.is_file() || metadata.mode() & 0o111 == 0 {
        return Err(io::Error::other(
            "Precheck Worker test helper must be an absolute executable file",
        ));
    }
    Ok(path)
}

fn failed(diagnostic: String) -> Outcome {
    Outcome::Stopped {
        state: FiringState::Failed,
        skip: None,
        diagnostic,
    }
}

fn validate_request(request: &Request) -> io::Result<()> {
    if request.precheck.command.is_empty()
        || request.precheck.command.len() > crate::automations::MAX_PRECHECK_BYTES
        || request.precheck.command.contains('\0')
        || !(1..=MAX_PRECHECK_SECONDS).contains(&request.precheck.timeout_seconds)
        || !request.directory.is_absolute()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid precheck request",
        ));
    }
    Ok(())
}

fn validate_root_if_present(root: &Path) -> io::Result<bool> {
    crate::secure_file::reject_symlink_components(root)?;
    match root.symlink_metadata() {
        Ok(meta) => {
            if !meta.is_dir() || meta.uid() != current_uid() || meta.mode() & 0o022 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Precheck root is not a safely owned directory",
                ));
            }
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn is_unlaunched_staging_name(name: &str) -> bool {
    [".request-", ".lease-"].iter().any(|prefix| {
        name.strip_prefix(prefix).is_some_and(|suffix| {
            Uuid::parse_str(suffix).is_ok_and(|id| id.hyphenated().to_string() == suffix)
        })
    })
}

fn is_synthetic_unknown_start(path: &Path, firing: Uuid, revision: u64) -> io::Result<bool> {
    let started: Started = read_record(path)?;
    if started.firing != firing || started.revision != revision {
        return Err(io::Error::other(
            "Precheck start proof belongs to another firing",
        ));
    }
    Ok(started.pid == 0 && started.start == 0)
}

fn is_synthetic_lease_bytes(locked: &mut crate::instance::OwnedLock) -> io::Result<bool> {
    locked.file_mut().seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::with_capacity(5);
    locked.file_mut().take(5).read_to_end(&mut bytes)?;
    Ok(bytes == b"null")
}

fn private_file(path: &Path) -> io::Result<File> {
    crate::secure_file::reject_symlink_components(path)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > MAX_RECORD
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unsafe precheck file",
        ));
    }
    Ok(file)
}

fn read_record<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    let file = private_file(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_RECORD + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_RECORD as usize {
        return Err(io::Error::other("Precheck record exceeds its limit"));
    }
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

fn create_record(directory: &Path, name: &str, record: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(record).map_err(io::Error::other)?;
    if bytes.len() > MAX_RECORD as usize {
        return Err(io::Error::other("Precheck record exceeds its limit"));
    }
    let temporary = directory.join(format!(".{name}-{}", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&temporary)?;
    let result = (|| {
        file.write_all(&bytes)?;
        file.sync_all()?;
        // Atomic no-replace rename preserves one-link private-file identity
        // throughout publication, including a concurrent restart reader.
        let root = crate::fs_safety::Root::open(directory)?;
        crate::fs_safety::rename_new_within(
            &root,
            temporary.file_name().expect("temporary leaf"),
            name.as_ref(),
        )
        .map_err(io::Error::other)?;
        File::open(directory)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retirement_staging_reclaims_only_private_original_candidates() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let root = tempfile::tempdir().unwrap();
        crate::secure_file::prepare_private_directory(root.path()).unwrap();
        let staging_path = || {
            root.path()
                .join(format!(".{}.retired-{}", Uuid::new_v4(), Uuid::new_v4()))
        };
        let write_private = |path: &Path, bytes: &[u8]| {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .unwrap()
                .write_all(bytes)
                .unwrap();
        };

        let abandoned = staging_path();
        #[cfg(target_os = "linux")]
        let unreadable = staging_path();
        let unrelated = root.path().join(format!(
            ".{}.retired-{}.tmp",
            Uuid::new_v4(),
            Uuid::new_v4()
        ));
        let noncanonical = root.path().join(format!(
            ".EEEEEEEE-0000-4000-8000-000000000000.retired-{}",
            Uuid::new_v4()
        ));
        let exposed = staging_path();
        let oversized = staging_path();
        let linked = staging_path();
        let alias = root.path().join("alias");
        let symbolic = staging_path();
        let directory = staging_path();
        let replaced = staging_path();
        let stashed = root.path().join("original");
        let publishing = Uuid::new_v4();
        let active = root
            .path()
            .join(format!(".{publishing}.retired-{}", Uuid::new_v4()));
        let published = root.path().join(retirement_name(publishing));
        for path in [
            &abandoned,
            &unrelated,
            &noncanonical,
            &exposed,
            &linked,
            &replaced,
            &active,
        ] {
            write_private(path, b"partial");
        }
        #[cfg(target_os = "linux")]
        {
            write_private(&unreadable, b"");
            fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
        }
        write_private(&oversized, &vec![0; (MAX_RETIREMENT_RECORD + 1) as usize]);
        fs::set_permissions(&exposed, fs::Permissions::from_mode(0o644)).unwrap();
        fs::hard_link(&linked, &alias).unwrap();
        symlink(&alias, &symbolic).unwrap();
        fs::create_dir(&directory).unwrap();
        let mut census = open_precheck_census(root.path()).unwrap();
        let entries = census.by_ref().collect::<Result<Vec<_>, _>>().unwrap();
        fs::rename(&replaced, &stashed).unwrap();
        write_private(&replaced, b"replacement");
        // Publication can finish while the census waits for the workers lock.
        fs::rename(&active, &published).unwrap();

        for entry in entries {
            if let Err(error) =
                reclaim_retirement_staging(census.fd().unwrap(), entry.file_name(), entry.ino())
            {
                assert_eq!(error.kind(), io::ErrorKind::NotFound);
                assert_eq!(
                    entry.file_name().to_bytes(),
                    active.file_name().unwrap().as_encoded_bytes()
                );
            }
        }
        assert!(!abandoned.exists());
        #[cfg(target_os = "linux")]
        assert!(!unreadable.exists());
        for path in [
            unrelated,
            noncanonical,
            exposed,
            oversized,
            linked,
            alias,
            symbolic,
            directory,
            stashed,
        ] {
            assert!(path.symlink_metadata().is_ok(), "{}", path.display());
        }
        assert_eq!(fs::read(replaced).unwrap(), b"replacement");
        assert_eq!(fs::read(published).unwrap(), b"partial");
    }

    #[test]
    fn retirement_staging_uses_the_original_census_directory() {
        use std::os::unix::fs::symlink;

        let fixture = crate::fixture_tempdir().unwrap();
        let original = fixture.path().join("parent");
        let moved = fixture.path().join("moved");
        let replacement = fixture.path().join("replacement");
        let name = format!(".{}.retired-{}", Uuid::new_v4(), Uuid::new_v4());
        for parent in [&original, &replacement] {
            let root = parent.join("prechecks");
            crate::secure_file::prepare_private_directory(&root).unwrap();
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(root.join(&name))
                .unwrap();
        }
        let root = original.join("prechecks");
        let configured_root = root.join("../prechecks");
        let mut census = open_precheck_census(&configured_root).unwrap();
        fs::rename(&original, &moved).unwrap();
        symlink(&replacement, &original).unwrap();
        assert!(open_precheck_census(&configured_root).is_err());
        let entry = census
            .by_ref()
            .map(Result::unwrap)
            .find(|entry| entry.file_name().to_bytes() == name.as_bytes())
            .unwrap();
        reclaim_retirement_staging(census.fd().unwrap(), entry.file_name(), entry.ino()).unwrap();
        assert!(!moved.join("prechecks").join(&name).exists());
        assert!(replacement.join("prechecks").join(&name).exists());
    }

    #[test]
    fn receipt_publication_is_private_atomic_and_cannot_replace_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let firing = Uuid::new_v4();
        let receipt = Receipt {
            firing,
            revision: 7,
            outcome: Outcome::Passed,
        };
        create_record(directory.path(), "receipt", &receipt).unwrap();
        let file = private_file(&directory.path().join("receipt")).unwrap();
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
        assert_eq!(file.metadata().unwrap().nlink(), 1);
        assert!(
            create_record(
                directory.path(),
                "receipt",
                &Receipt {
                    firing,
                    revision: 8,
                    outcome: failed("replacement".into()),
                }
            )
            .is_err()
        );
        let restored: Receipt = read_record(&directory.path().join("receipt")).unwrap();
        assert_eq!(restored.revision, 7);
        assert_eq!(restored.outcome, Outcome::Passed);
    }

    #[test]
    fn unlocked_worker_without_receipt_is_never_inferred_successful() {
        let root = tempfile::tempdir().unwrap();
        crate::secure_file::prepare_private_directory(root.path()).unwrap();
        assert_eq!(root.path().metadata().unwrap().mode() & 0o777, 0o700);
        let firing = Uuid::new_v4();
        let directory = root.path().join(firing.to_string());
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(directory.join("lease"))
            .unwrap();
        let mut worker = Worker::recover(root.path(), firing, 1);
        // Its owner ended before it saved a start, so the command never ran.
        assert!(matches!(
            worker.status().unwrap(),
            Status::Complete(Outcome::Stopped {
                state: FiringState::Failed,
                ..
            })
        ));
        create_record(
            &directory,
            "started",
            &Started {
                firing,
                revision: 1,
                boot: crate::daemon::read_boot_id().unwrap(),
                pid: std::process::id(),
                start: 1,
            },
        )
        .unwrap();
        // This one may have launched it.
        assert!(matches!(
            worker.status().unwrap(),
            Status::CleanupUnconfirmed
        ));
        let lease = crate::instance::owned_file_lock(lease, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        assert!(matches!(worker.status().unwrap(), Status::Running));
        create_record(
            &directory,
            "receipt",
            &Receipt {
                firing,
                revision: 1,
                outcome: Outcome::Passed,
            },
        )
        .unwrap();
        assert!(matches!(
            worker.status().unwrap(),
            Status::Complete(Outcome::Passed)
        ));
        assert!(
            !worker.retire().unwrap(),
            "receipt publication is not owner exit"
        );
        assert!(directory.join("receipt").exists());
        drop(lease);
        assert!(worker.retire().unwrap());
        assert!(
            !directory.exists(),
            "settled proof files are reclaimed after owner exit"
        );
        assert_eq!(
            Worker::retirement_revision(root.path(), firing).unwrap(),
            Some(1)
        );
        worker.forget_retirement().unwrap();
        assert_eq!(
            Worker::retirement_revision(root.path(), firing).unwrap(),
            None
        );
    }

    fn retirement_fixture() -> (tempfile::TempDir, Worker, Retirement) {
        let root = tempfile::tempdir().unwrap();
        crate::secure_file::prepare_private_directory(root.path()).unwrap();
        assert_eq!(root.path().metadata().unwrap().mode() & 0o777, 0o700);
        let firing = Uuid::new_v4();
        let directory = root.path().join(firing.to_string());
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(directory.join("lease"))
            .unwrap();
        create_record(
            &directory,
            "receipt",
            &Receipt {
                firing,
                revision: 1,
                outcome: Outcome::Passed,
            },
        )
        .unwrap();
        let identity = directory.metadata().unwrap();
        let retirement = Retirement {
            version: RETIREMENT_VERSION,
            firing,
            revision: 1,
            device: identity.dev(),
            inode: identity.ino(),
        };
        let worker = Worker::recover(root.path(), firing, 1);
        (root, worker, retirement)
    }

    #[test]
    fn durable_retirement_replays_full_and_partial_unlink_without_replacing_evidence() {
        for partial in [false, true] {
            let (root, mut worker, retirement) = retirement_fixture();
            let marker = root.path().join(retirement_name(retirement.firing));
            if partial {
                // A previously published receipt survives a crash after the
                // final lease unlink but before removing the same directory.
                create_record(
                    root.path(),
                    &retirement_name(retirement.firing),
                    &retirement,
                )
                .unwrap();
                fs::remove_file(worker.directory.join("receipt")).unwrap();
                fs::remove_file(worker.directory.join("lease")).unwrap();
            } else {
                let lease = private_file(&worker.directory.join("lease")).unwrap();
                let lease =
                    crate::instance::owned_file_lock(lease, libc::LOCK_EX | libc::LOCK_NB).unwrap();
                assert!(!worker.retire().unwrap());
                assert!(!marker.exists(), "live lease cannot mint retirement proof");
                drop(lease);
                assert!(worker.retire().unwrap());
            }
            let original = fs::read(&marker).unwrap();
            assert!(worker.retire().unwrap());
            assert!(!worker.directory.exists());
            assert_eq!(fs::read(&marker).unwrap(), original);
            let target = root.path().metadata().unwrap();
            let request = Request {
                firing: retirement.firing,
                revision: 1,
                directory: root.path().into(),
                target_identity: crate::automations::DirectoryIdentity {
                    device: target.dev(),
                    inode: target.ino(),
                },
                precheck: Precheck {
                    command: "exit 7".into(),
                    timeout_seconds: 5,
                },
            };
            assert_eq!(
                Worker::launch(root.path(), &request)
                    .err()
                    .unwrap()
                    .error
                    .kind(),
                io::ErrorKind::AlreadyExists
            );
            let mut wrong = Worker::recover(root.path(), retirement.firing, 2);
            assert!(wrong.retire().is_err());
            assert!(marker.exists());
            let mut recovered = Worker::recover(root.path(), retirement.firing, 1);
            assert!(recovered.retire().unwrap());
            std::os::unix::fs::symlink(root.path().join("missing-target"), &recovered.directory)
                .unwrap();
            assert!(
                recovered.retire().is_err(),
                "dangling replacement is not absence"
            );
            assert!(recovered.forget_retirement().is_err());
            assert!(
                marker.exists(),
                "final cleanup erased a dangling replacement's custody"
            );
            fs::remove_file(&recovered.directory).unwrap();
            let mut replacement = retirement.clone();
            replacement.inode += 1;
            fs::remove_file(&marker).unwrap();
            create_record(
                root.path(),
                &retirement_name(retirement.firing),
                &replacement,
            )
            .unwrap();
            assert!(recovered.forget_retirement().is_err());
            assert!(
                marker.exists(),
                "same-ID replacement retirement proof was removed"
            );
            fs::remove_file(&marker).unwrap();
            create_record(
                root.path(),
                &retirement_name(retirement.firing),
                &retirement,
            )
            .unwrap();
            recovered.forget_retirement().unwrap();
            assert!(!marker.exists());
            assert!(
                recovered.retire().unwrap(),
                "exact post-ACK fsync retry remains possible"
            );
        }
    }

    #[test]
    fn only_a_launch_that_left_nothing_reports_nothing_created() {
        let root = tempfile::tempdir().unwrap();
        let firing = Uuid::new_v4();
        let target = root.path().metadata().unwrap();
        let request = Request {
            firing,
            revision: 1,
            directory: root.path().into(),
            target_identity: crate::automations::DirectoryIdentity {
                device: target.dev(),
                inode: target.ino(),
            },
            precheck: Precheck {
                command: "exit 7".into(),
                timeout_seconds: 5,
            },
        };
        // The private root cannot exist: nothing was made.
        let blocked = root.path().join("file");
        fs::write(&blocked, b"").unwrap();
        let failure = Worker::launch(&blocked, &request).err().unwrap();
        assert!(failure.nothing_created, "{failure:?}");

        // Another owner's directory or receipt is not ours to call absent.
        let private = root.path().join("private");
        crate::secure_file::prepare_private_directory(&private).unwrap();
        fs::create_dir(private.join(firing.to_string())).unwrap();
        let failure = Worker::launch(&private, &request).err().unwrap();
        assert_eq!(failure.error.kind(), io::ErrorKind::AlreadyExists);
        assert!(!failure.nothing_created);
        fs::remove_dir(private.join(firing.to_string())).unwrap();
        fs::write(private.join(retirement_name(firing)), b"").unwrap();
        let failure = Worker::launch(&private, &request).err().unwrap();
        assert_eq!(failure.error.kind(), io::ErrorKind::AlreadyExists);
        assert!(!failure.nothing_created);
    }

    #[test]
    fn retirement_refuses_missing_legacy_and_replaced_directories() {
        let root = tempfile::tempdir().unwrap();
        crate::secure_file::prepare_private_directory(root.path()).unwrap();
        assert_eq!(root.path().metadata().unwrap().mode() & 0o777, 0o700);
        let firing = Uuid::new_v4();
        let mut missing = Worker::recover(root.path(), firing, 1);
        assert!(missing.retire().is_err());
        crate::secure_file::prepare_private_directory(&missing.directory).unwrap();
        assert!(
            missing.retire().is_err(),
            "an empty legacy directory is not cleanup proof"
        );
        assert!(missing.directory.exists());
        assert!(!root.path().join(retirement_name(firing)).exists());

        let (root, mut worker, retirement) = retirement_fixture();
        create_record(
            root.path(),
            &retirement_name(retirement.firing),
            &retirement,
        )
        .unwrap();
        let original = root.path().join("original-directory");
        fs::rename(&worker.directory, &original).unwrap();
        crate::secure_file::prepare_private_directory(&worker.directory).unwrap();
        fs::write(
            worker.directory.join("replacement"),
            b"preserve replacement",
        )
        .unwrap();
        assert!(
            worker
                .retire()
                .unwrap_err()
                .to_string()
                .contains("replaced")
        );
        assert_eq!(
            fs::read(worker.directory.join("replacement")).unwrap(),
            b"preserve replacement"
        );
        assert!(original.join("receipt").exists());
        assert!(
            root.path()
                .join(retirement_name(retirement.firing))
                .exists()
        );

        let (root, mut worker, retirement) = retirement_fixture();
        create_record(
            root.path(),
            &retirement_name(retirement.firing),
            &retirement,
        )
        .unwrap();
        let original = root.path().join("original-directory");
        fs::rename(&worker.directory, &original).unwrap();
        std::os::unix::fs::symlink(root.path().join("missing-target"), &worker.directory).unwrap();
        assert!(worker.retire().is_err());
        assert!(
            worker
                .directory
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(original.join("receipt").exists());
        assert!(
            root.path()
                .join(retirement_name(retirement.firing))
                .exists()
        );
    }

    #[test]
    fn retirement_receipts_reject_foreign_unsafe_malformed_and_oversized_records() {
        use std::os::unix::fs::PermissionsExt;
        for case in 0..9 {
            let (root, mut worker, mut retirement) = retirement_fixture();
            let marker = root.path().join(retirement_name(retirement.firing));
            match case {
                0 => retirement.version += 1,
                1 => retirement.firing = Uuid::new_v4(),
                2 => retirement.revision += 1,
                3 => retirement.inode += 1,
                _ => {}
            }
            match case {
                4 => fs::write(&marker, b"malformed private receipt").unwrap(),
                5 => fs::write(&marker, vec![b'x'; MAX_RETIREMENT_RECORD as usize + 1]).unwrap(),
                _ => create_record(
                    root.path(),
                    marker.file_name().unwrap().to_str().unwrap(),
                    &retirement,
                )
                .unwrap(),
            }
            fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();
            if case == 6 {
                fs::set_permissions(&marker, fs::Permissions::from_mode(0o644)).unwrap();
            } else if case == 7 {
                let target = root.path().join("saved-receipt");
                fs::rename(&marker, &target).unwrap();
                std::os::unix::fs::symlink(&target, &marker).unwrap();
            } else if case == 8 {
                fs::hard_link(&marker, root.path().join("extra-link")).unwrap();
            }
            assert!(worker.retire().is_err(), "unsafe receipt case {case}");
            assert!(worker.directory.join("lease").exists());
            assert!(worker.directory.join("receipt").exists());
            assert!(marker.symlink_metadata().is_ok());
        }
    }

    #[test]
    fn recovery_rejects_a_receipt_for_another_revision_or_a_symlink() {
        let root = tempfile::tempdir().unwrap();
        let firing = Uuid::new_v4();
        let directory = root.path().join(firing.to_string());
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        create_record(
            &directory,
            "receipt",
            &Receipt {
                firing,
                revision: 3,
                outcome: Outcome::Passed,
            },
        )
        .unwrap();
        assert!(Worker::recover(root.path(), firing, 2).status().is_err());
        std::os::unix::fs::symlink(directory.join("receipt"), directory.join("alias")).unwrap();
        assert!(read_record::<Receipt>(&directory.join("alias")).is_err());
    }

    #[test]
    fn a_started_launch_without_receipt_is_settled_by_the_next_boot() {
        let root = tempfile::tempdir().unwrap();
        crate::secure_file::prepare_private_directory(root.path()).unwrap();
        let firing = Uuid::new_v4();
        let directory = root.path().join(firing.to_string());
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(directory.join("lease"))
            .unwrap();
        create_record(
            &directory,
            "started",
            &Started {
                firing,
                revision: 1,
                boot: crate::daemon::read_boot_id().unwrap(),
                pid: std::process::id(),
                start: 1,
            },
        )
        .unwrap();
        for _ in 0..2 {
            assert!(matches!(
                Worker::recover(root.path(), firing, 1).status().unwrap(),
                Status::CleanupUnconfirmed
            ));
        }
        assert!(
            Worker::recover(root.path(), firing, 1)
                .discard_unlaunched()
                .is_err(),
            "a real started precheck cannot be discarded as unlaunched"
        );
        let target = root.path().metadata().unwrap();
        let request = Request {
            firing,
            revision: 1,
            directory: root.path().into(),
            target_identity: crate::automations::DirectoryIdentity {
                device: target.dev(),
                inode: target.ino(),
            },
            precheck: Precheck {
                command: "exit 0".into(),
                timeout_seconds: 5,
            },
        };
        let refused = Worker::launch(root.path(), &request).err().unwrap();
        assert_eq!(refused.error.kind(), io::ErrorKind::AlreadyExists);

        let path = directory.join("started");
        let mut started: Started = read_record(&path).unwrap();
        started.boot = crate::model::BootId::new("previous-kernel-boot");
        fs::remove_file(&path).unwrap();
        create_record(&directory, "started", &started).unwrap();
        let mut worker = Worker::recover(root.path(), firing, 1);
        assert!(matches!(
            worker.status().unwrap(),
            Status::Complete(Outcome::Stopped {
                state: FiringState::Interrupted,
                ..
            })
        ));
        assert!(worker.retire().unwrap());
        assert!(!directory.exists());
    }

    #[test]
    fn no_lease_proves_not_launched_across_pre_lease_and_legacy_unknown_start_states() {
        use std::os::unix::fs::PermissionsExt;

        let write_private = |path: &Path, bytes: &[u8]| {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .unwrap()
                .write_all(bytes)
                .unwrap();
        };
        let synthetic_started = |directory: &Path, firing: Uuid, revision: u64| {
            create_record(
                directory,
                "started",
                &Started {
                    firing,
                    revision,
                    boot: crate::daemon::read_boot_id().unwrap(),
                    pid: 0,
                    start: 0,
                },
            )
            .unwrap();
        };

        // 0: root does not exist yet
        // 1: root exists (0o755) without firing directory
        // 2: empty private firing directory
        // 3: pre-lease request and staging temp files without a lease
        // 4: partial legacy unknown-start (synthetic started without lease)
        // 5: full legacy unknown-start (synthetic started + b"null" lease + request)
        for case in 0..=5 {
            let base = tempfile::tempdir().unwrap();
            let root = base.path().join("prechecks");
            let firing = Uuid::new_v4();
            let directory = root.join(firing.to_string());
            match case {
                0 => {}
                1 => {
                    fs::create_dir(&root).unwrap();
                    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
                }
                2 => {
                    crate::secure_file::prepare_private_directory(&root).unwrap();
                    crate::secure_file::prepare_private_directory(&directory).unwrap();
                }
                3 => {
                    crate::secure_file::prepare_private_directory(&root).unwrap();
                    crate::secure_file::prepare_private_directory(&directory).unwrap();
                    write_private(&directory.join("request"), b"{}");
                    write_private(
                        &directory.join(format!(".request-{}", Uuid::new_v4())),
                        b"partial",
                    );
                    write_private(
                        &directory.join(format!(".lease-{}", Uuid::new_v4())),
                        b"null",
                    );
                }
                4 => {
                    crate::secure_file::prepare_private_directory(&root).unwrap();
                    crate::secure_file::prepare_private_directory(&directory).unwrap();
                    synthetic_started(&directory, firing, 1);
                }
                5 => {
                    crate::secure_file::prepare_private_directory(&root).unwrap();
                    crate::secure_file::prepare_private_directory(&directory).unwrap();
                    write_private(&directory.join("request"), b"{}");
                    synthetic_started(&directory, firing, 1);
                    create_record(&directory, "lease", &()).unwrap();
                }
                _ => unreachable!(),
            }
            let mut worker = Worker::recover(&root, firing, 1);
            assert!(
                matches!(worker.status().unwrap(), Status::NotLaunched),
                "case {case} must prove NotLaunched"
            );
            if case <= 1 {
                assert!(
                    !directory.exists(),
                    "case {case}: status() must not fabricate files on disk"
                );
            }
            if case == 3 {
                assert!(
                    !directory.join("started").exists() && !directory.join("lease").exists(),
                    "pre-lease status() must not synthesize started or lease"
                );
            }
            worker.discard_unlaunched().unwrap();
            assert!(
                !directory.exists(),
                "case {case}: discard_unlaunched must leave no firing directory"
            );
            // Calling discard_unlaunched again is idempotent once absent.
            worker.discard_unlaunched().unwrap();
        }
    }

    #[test]
    fn unreadable_or_unsafe_lease_and_unexpected_files_fail_closed() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let write_private = |path: &Path, bytes: &[u8]| {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .unwrap()
                .write_all(bytes)
                .unwrap();
        };
        let setup = || {
            let root = tempfile::tempdir().unwrap();
            crate::secure_file::prepare_private_directory(root.path()).unwrap();
            let firing = Uuid::new_v4();
            let directory = root.path().join(firing.to_string());
            crate::secure_file::prepare_private_directory(&directory).unwrap();
            (root, firing, directory)
        };

        // 1. Unsafe mode (0o644) lease fails closed.
        {
            let (root, firing, directory) = setup();
            write_private(&directory.join("lease"), b"");
            fs::set_permissions(directory.join("lease"), fs::Permissions::from_mode(0o644))
                .unwrap();
            let mut worker = Worker::recover(root.path(), firing, 1);
            assert!(worker.status().is_err());
            assert!(worker.discard_unlaunched().is_err());
            assert!(directory.join("lease").exists());
        }

        // 2. Unreadable (0o000) lease fails closed for non-root users.
        if unsafe { libc::geteuid() } != 0 {
            let (root, firing, directory) = setup();
            write_private(&directory.join("lease"), b"");
            fs::set_permissions(directory.join("lease"), fs::Permissions::from_mode(0o000))
                .unwrap();
            let mut worker = Worker::recover(root.path(), firing, 1);
            assert!(worker.status().is_err());
            assert!(worker.discard_unlaunched().is_err());
            assert!(directory.join("lease").exists());
        }

        // 3. Symlink (valid and dangling), directory, and hardlinked leases fail closed.
        for kind in ["symlink", "dangling", "dir", "hardlink"] {
            let (root, firing, directory) = setup();
            let lease = directory.join("lease");
            match kind {
                "symlink" => {
                    let target = root.path().join("target");
                    write_private(&target, b"");
                    symlink(&target, &lease).unwrap();
                }
                "dangling" => {
                    symlink(root.path().join("missing"), &lease).unwrap();
                }
                "dir" => {
                    crate::secure_file::prepare_private_directory(&lease).unwrap();
                }
                "hardlink" => {
                    write_private(&lease, b"");
                    fs::hard_link(&lease, root.path().join("alias")).unwrap();
                }
                _ => unreachable!(),
            }
            let mut worker = Worker::recover(root.path(), firing, 1);
            assert!(worker.status().is_err(), "lease kind {kind}");
            assert!(worker.discard_unlaunched().is_err(), "lease kind {kind}");
            assert!(lease.symlink_metadata().is_ok(), "lease kind {kind}");
        }

        // 4. Real 0-byte lease paired with synthetic pid:0 started must stay
        //    CleanupUnconfirmed and refuse discard.
        {
            let (root, firing, directory) = setup();
            write_private(&directory.join("lease"), b"");
            create_record(
                &directory,
                "started",
                &Started {
                    firing,
                    revision: 1,
                    boot: crate::daemon::read_boot_id().unwrap(),
                    pid: 0,
                    start: 0,
                },
            )
            .unwrap();
            let mut worker = Worker::recover(root.path(), firing, 1);
            assert!(matches!(
                worker.status().unwrap(),
                Status::CleanupUnconfirmed
            ));
            assert!(worker.discard_unlaunched().is_err());
            assert!(directory.join("lease").exists());
        }

        // 5. Locked synthetic lease reports Running and refuses discard.
        {
            let (root, firing, directory) = setup();
            create_record(
                &directory,
                "started",
                &Started {
                    firing,
                    revision: 1,
                    boot: crate::daemon::read_boot_id().unwrap(),
                    pid: 0,
                    start: 0,
                },
            )
            .unwrap();
            create_record(&directory, "lease", &()).unwrap();
            let held = private_file(&directory.join("lease")).unwrap();
            let _lock =
                crate::instance::owned_file_lock(held, libc::LOCK_EX | libc::LOCK_NB).unwrap();
            let mut worker = Worker::recover(root.path(), firing, 1);
            assert!(matches!(worker.status().unwrap(), Status::Running));
            assert!(worker.discard_unlaunched().is_err());
        }

        // 6. Without lease: real started, corrupt started, wrong-revision
        //    started, unexpected files, staging files for started/receipt,
        //    unsafe permissions, >8 entries, symlink/unsafe directory, and
        //    existing retirement record all fail closed.
        for case in 0..=11 {
            let (root, firing, directory) = setup();
            match case {
                0 => create_record(
                    &directory,
                    "started",
                    &Started {
                        firing,
                        revision: 1,
                        boot: crate::daemon::read_boot_id().unwrap(),
                        pid: std::process::id(),
                        start: 1,
                    },
                )
                .unwrap(),
                1 => write_private(&directory.join("started"), b"not-json"),
                2 => create_record(
                    &directory,
                    "started",
                    &Started {
                        firing,
                        revision: 2,
                        boot: crate::daemon::read_boot_id().unwrap(),
                        pid: 0,
                        start: 0,
                    },
                )
                .unwrap(),
                3 => write_private(&directory.join("cancel"), b""),
                4 => write_private(&directory.join("extra"), b""),
                5 => write_private(
                    &directory.join(format!(".started-{}", Uuid::new_v4())),
                    b"{}",
                ),
                6 => write_private(
                    &directory.join(format!(".receipt-{}", Uuid::new_v4())),
                    b"{}",
                ),
                7 => {
                    write_private(&directory.join("request"), b"{}");
                    fs::set_permissions(
                        directory.join("request"),
                        fs::Permissions::from_mode(0o644),
                    )
                    .unwrap();
                }
                8 => {
                    for _ in 0..9 {
                        write_private(
                            &directory.join(format!(".request-{}", Uuid::new_v4())),
                            b"{}",
                        );
                    }
                }
                9 => {
                    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
                }
                10 => {
                    fs::remove_dir(&directory).unwrap();
                    symlink(root.path().join("missing"), &directory).unwrap();
                }
                11 => {
                    fs::remove_dir(&directory).unwrap();
                    write_private(&root.path().join(retirement_name(firing)), b"{}");
                }
                _ => unreachable!(),
            }
            let mut worker = Worker::recover(root.path(), firing, 1);
            assert!(worker.status().is_err(), "fail-closed case {case}");
            assert!(
                worker.discard_unlaunched().is_err(),
                "fail-closed case {case}"
            );
        }

        // 7. Legacy synthetic pair with an unexpected extra file fails closed.
        {
            let (root, firing, directory) = setup();
            create_record(
                &directory,
                "started",
                &Started {
                    firing,
                    revision: 1,
                    boot: crate::daemon::read_boot_id().unwrap(),
                    pid: 0,
                    start: 0,
                },
            )
            .unwrap();
            create_record(&directory, "lease", &()).unwrap();
            write_private(&directory.join("extra"), b"unexpected");
            let mut worker = Worker::recover(root.path(), firing, 1);
            assert!(worker.status().is_err());
            assert!(worker.discard_unlaunched().is_err());
            assert!(directory.join("lease").exists());
            assert!(directory.join("extra").exists());
        }

        // 8. World-writable root (0o777) fails closed whether or not the
        //    firing directory exists.
        for absent in [false, true] {
            let (root, firing, directory) = setup();
            if absent {
                fs::remove_dir(&directory).unwrap();
            }
            fs::set_permissions(root.path(), fs::Permissions::from_mode(0o777)).unwrap();
            let mut worker = Worker::recover(root.path(), firing, 1);
            assert!(worker.status().is_err(), "0o777 root absent={absent}");
            assert!(
                worker.discard_unlaunched().is_err(),
                "0o777 root absent={absent}"
            );
            fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    #[test]
    fn another_kernel_boot_proves_cleanup_but_never_a_successful_precheck() {
        let root = tempfile::tempdir().unwrap();
        let firing = Uuid::new_v4();
        let directory = root.path().join(firing.to_string());
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        create_record(&directory, "lease", &()).unwrap();
        create_record(
            &directory,
            "started",
            &Started {
                firing,
                revision: 1,
                boot: crate::model::BootId::new("previous-kernel-boot"),
                pid: std::process::id(),
                start: 1,
            },
        )
        .unwrap();
        assert!(matches!(
            Worker::recover(root.path(), firing, 1).status().unwrap(),
            Status::Complete(Outcome::Stopped {
                state: FiringState::Interrupted,
                ..
            })
        ));
        assert!(Worker::recover(root.path(), firing, 2).status().is_err());
    }
}
