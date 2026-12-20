//! Boot-scoped storage for complete receipts. Runtime files remain the
//! interchange format for old helpers and stopped-store rollback.

use super::{Receipt, execution_exit, path, receipt_bytes, save_with_prefix};
use crate::{
    daemon::holder_registry::{self as registry, Kind, Record},
    model::{BootId, HostSessionProof},
    secure_file::open_existing_private_file_readonly,
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

const CACHE: &str = "retained-final-snapshots";
const LOCATION: &str = "final-snapshot-storage";
const TEMPORARY: &str = ".actor-final-payload-";
const MAX_LOCATION: u64 = 32 * 1024;

#[derive(Serialize, Deserialize)]
struct Location {
    boot: BootId,
    machine: String,
    directory: PathBuf,
    // None seals disk publication before materializing receipts for rollback.
    writer: Option<HostSessionProof>,
}

fn fingerprint(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    base16ct::lower::encode_string(&Sha256::digest(bytes))
}

fn boot_prefix(boot: &BootId) -> String {
    fingerprint(boot.as_str().as_bytes())
}

fn directory_name(runtime: &Path, boot: &BootId) -> String {
    format!(
        "{}-{}",
        boot_prefix(boot),
        fingerprint(runtime.as_os_str().as_bytes())
    )
}

fn is_hash(part: &str) -> bool {
    part.len() == 64 && part.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn machine() -> Option<String> {
    #[cfg(target_os = "linux")]
    if let Ok(id) = fs::read_to_string("/etc/machine-id")
        && !id.trim().is_empty()
    {
        return Some(fingerprint(id.trim().as_bytes()));
    }
    crate::mobile::host_name().map(|name| fingerprint(name.as_bytes()))
}

fn private_directory(path: &Path) -> io::Result<()> {
    crate::secure_file::reject_symlink_components(path)?;
    crate::secure_file::validate_owned_directory(path)?;
    if fs::symlink_metadata(path)?.mode() & 0o777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "retained snapshot directory must have mode 0700",
        ));
    }
    Ok(())
}

fn existing_runtime(runtime: &Path) -> Result<bool, String> {
    match private_directory(runtime) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

fn lock(runtime: &Path, operation: i32) -> Result<crate::instance::OwnedLock, String> {
    crate::instance::owned_lock(&runtime.join("final-snapshot.lock"), operation)
        .map_err(|error| error.to_string())
}

fn read_location(runtime: &Path, boot: &BootId) -> Result<Option<Location>, String> {
    let Some(file) = open_private(&runtime.join(LOCATION))? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(MAX_LOCATION + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_LOCATION {
        return Err("Retained snapshot location is oversized".into());
    }
    let location: Location = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    let machine = location.directory.parent();
    if !is_hash(&location.machine)
        || machine.and_then(Path::file_name) != Some(OsStr::new(&location.machine))
        || machine.and_then(Path::parent).and_then(Path::file_name) != Some(OsStr::new(CACHE))
        || location.directory.file_name()
            != Some(OsStr::new(&directory_name(runtime, &location.boot)))
    {
        return Err("Retained snapshot location does not belong to this runtime and boot".into());
    }
    Ok((location.boot == *boot).then_some(location))
}

fn machine_root(location: &Location) -> &Path {
    location
        .directory
        .parent()
        .expect("validated snapshot location")
}

fn validate_location(location: &Location) -> Result<(), String> {
    let machine = machine_root(location);
    let cache = machine.parent().expect("validated snapshot cache root");
    private_directory(cache)
        .and_then(|()| private_directory(machine))
        .and_then(|()| private_directory(&location.directory))
        .map_err(|error| error.to_string())
}

fn write_location(runtime: &Path, location: &Location) -> Result<(), String> {
    let bytes = serde_json::to_vec(location).map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_LOCATION {
        return Err("Retained snapshot location is oversized".into());
    }
    save(&runtime.join(LOCATION), &bytes)
}

fn open_private(path: &Path) -> Result<Option<File>, String> {
    let mut opened = open_existing_private_file_readonly(path);
    // A reader can open the old inode just before migration unlinks it.
    // Its link count then fails validation even though the new copy exists.
    if opened
        .as_ref()
        .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
    {
        opened = open_existing_private_file_readonly(path);
    }
    match opened {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn payload_name(name: &OsStr) -> bool {
    let path = Path::new(name);
    matches!(
        path.extension().and_then(OsStr::to_str),
        Some("final" | "final-spared")
    )
}

fn runtime_path(path: &Path) -> &Path {
    path.parent().expect("receipt has a runtime directory")
}

pub(super) fn disk_path(record: &Record, runtime_file: &Path) -> Result<Option<PathBuf>, String> {
    let Some(location) = read_location(runtime_path(runtime_file), &record.boot)? else {
        return Ok(None);
    };
    validate_location(&location)?;
    Ok(Some(
        location
            .directory
            .join(runtime_file.file_name().expect("receipt name")),
    ))
}

pub(super) fn open(record: &Record) -> Result<Option<(File, PathBuf)>, String> {
    let exact = path(record)?;
    if let Some(file) = open_private(&exact)? {
        return Ok(Some((file, exact)));
    }
    let disk = disk_path(record, &exact)?;
    if let Some(path) = &disk
        && let Some(file) = open_private(path)?
    {
        return Ok(Some((file, path.clone())));
    }
    #[cfg(target_os = "macos")]
    {
        let spared = exact.with_extension("final-spared");
        if let Some(file) = open_private(&spared)? {
            return Ok(Some((file, spared)));
        }
        if let Some(path) = disk.map(|path| path.with_extension("final-spared"))
            && let Some(file) = open_private(&path)?
        {
            return Ok(Some((file, path)));
        }
    }
    Ok(None)
}

pub(super) fn save(path: &Path, bytes: &[u8]) -> Result<(), String> {
    save_with_prefix(path, bytes, TEMPORARY)
}

pub(super) fn publish(path: &Path, proof: &HostSessionProof, bytes: &[u8]) -> Result<(), String> {
    let runtime = runtime_path(path);
    let _gate = lock(runtime, libc::LOCK_SH)?;
    let location = read_location(runtime, &proof.boot_id)
        .inspect_err(
            |error| tracing::warn!(%error, "Could not locate the retained snapshot disk cache"),
        )
        .ok()
        .flatten();
    if let Some(location) = location
        && location.writer.as_ref() == Some(proof)
        // A legacy copy is authoritative until a stopped helper's receipt is
        // migrated. Keep publishing there if a handoff left that copy in use.
        && open_private(path)?.is_none()
    {
        let result = validate_location(&location).and_then(|()| {
            save(
                &location
                    .directory
                    .join(path.file_name().expect("receipt name")),
                bytes,
            )
        });
        match result {
            Ok(()) => return Ok(()),
            Err(error) => {
                tracing::warn!(%error, "Could not publish final retained snapshot in the disk cache")
            }
        }
    }
    save(path, bytes)
}

pub(super) fn edit(path: &Path) -> Result<crate::instance::OwnedLock, String> {
    lock(runtime_path(path), libc::LOCK_EX)
}

pub fn start(proof: &HostSessionProof) -> Result<(), String> {
    let runtime = registry::directory(Kind::Native)?;
    crate::secure_file::prepare_private_directory(&runtime).map_err(|error| error.to_string())?;
    let _gate = lock(&runtime, libc::LOCK_EX)?;
    let mut location = match read_location(&runtime, &proof.boot_id)? {
        Some(location) => location,
        None => {
            let dirs = crate::instance::project_dirs()
                .ok_or("No per-user retained snapshot cache directory")?;
            let root = crate::transcript_cache::prepare_disk_root(&dirs.cache_dir().join(CACHE))
                .map_err(|error| error.to_string())?;
            let machine = machine().ok_or("No machine identity for the retained snapshot cache")?;
            let directory = root
                .join(&machine)
                .join(directory_name(&runtime, &proof.boot_id));
            crate::secure_file::prepare_private_directory(&directory)
                .map_err(|error| error.to_string())?;
            Location {
                boot: proof.boot_id.clone(),
                machine,
                directory,
                writer: None,
            }
        }
    };
    if !location
        .directory
        .try_exists()
        .map_err(|error| error.to_string())?
    {
        let root = machine_root(&location)
            .parent()
            .expect("validated snapshot cache root");
        if crate::transcript_cache::prepare_disk_root(root).map_err(|error| error.to_string())?
            != root
        {
            return Err("Retained snapshot cache directory changed after publication".into());
        }
        crate::secure_file::prepare_private_directory(&location.directory)
            .map_err(|error| error.to_string())?;
    }
    validate_location(&location)?;
    location.writer = Some(proof.clone());
    write_location(&runtime, &location)
}

/// Called with the daemon stopped. Every new helper publication uses the
/// runtime format from the moment this seals disk writes, even if copying
/// existing receipts is interrupted.
pub fn export(boot: &BootId) -> Result<(), String> {
    let runtime = registry::directory(Kind::Native)?;
    if !existing_runtime(&runtime)? {
        return Ok(());
    }
    let Some(mut location) = read_location(&runtime, boot)? else {
        return Ok(());
    };
    {
        let _gate = lock(&runtime, libc::LOCK_EX)?;
        location.writer = None;
        write_location(&runtime, &location)?;
    }
    validate_location(&location)?;
    for entry in fs::read_dir(&location.directory).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        if !payload_name(&entry.file_name()) {
            continue;
        }
        let _gate = lock(&runtime, libc::LOCK_EX)?;
        let Some(file) = open_private(&entry.path())? else {
            continue;
        };
        let target = runtime.join(entry.file_name());
        if let Some(legacy) = open_private(&target)? {
            let receipt = super::read_publication(legacy)?;
            let disk = super::read_publication(file)?;
            if receipt.identity != disk.identity || !matches_path(&receipt, &target, boot)? {
                return Err(
                    "Cannot replace a different legacy final snapshot during rollback".into(),
                );
            }
        } else {
            let bytes = receipt_bytes(file)?;
            save(&target, &bytes)?;
        }
        // A downgraded daemon can now compact or remove the runtime copy.
        // Never let a stale disk copy undo that work after re-upgrade.
        remove(&entry.path())?;
    }
    Ok(())
}

fn remove(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

fn temporary(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(TEMPORARY))
        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
}

fn sweep_temporary(runtime: &Path, directory: &Path) -> Result<(), String> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        if temporary(&entry.file_name()) {
            // All writers hold the same gate until rename. The entry either
            // disappears by the time we acquire it or its writer abandoned it.
            let _gate = lock(runtime, libc::LOCK_EX)?;
            remove(&entry.path())?;
        }
    }
    Ok(())
}

fn sweep_previous_boots(location: &Location, boot: &BootId) -> Result<(), String> {
    let current = boot_prefix(boot);
    for entry in fs::read_dir(machine_root(location)).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        let Some((boot, runtime)) = name.to_str().and_then(|name| name.split_once('-')) else {
            continue;
        };
        if boot != current && is_hash(boot) && is_hash(runtime) {
            match private_directory(&entry.path()).and_then(|()| fs::remove_dir_all(entry.path())) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
        }
    }
    Ok(())
}

fn migrate_legacy(location: &Location, runtime: &Path, boot: &BootId) -> Result<(), String> {
    for entry in fs::read_dir(runtime).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        if !payload_name(&entry.file_name()) {
            continue;
        }
        if let Err(error) = migrate_publication(location, boot, &entry.path()) {
            tracing::debug!(%error, "Legacy retained snapshot was kept");
        }
    }
    Ok(())
}

fn migrate_publication(location: &Location, boot: &BootId, file_path: &Path) -> Result<(), String> {
    let _gate = edit(file_path)?;
    let Some(file) = open_private(file_path)? else {
        return Ok(());
    };
    let before = file.metadata().map_err(|error| error.to_string())?;
    let bytes = receipt_bytes(file)?;
    let receipt: Receipt = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    if !matches_path(&receipt, file_path, boot)?
        || matches!(
            execution_exit::observe(&receipt.identity.record.holder)?,
            execution_exit::Observation::Running { .. }
        )
    {
        return Ok(());
    }
    // An older helper could rename its final publication just before exit,
    // after we opened the previous inode. Leave that newer file for a retry.
    let current = fs::symlink_metadata(file_path).map_err(|error| error.to_string())?;
    if before.dev() != current.dev() || before.ino() != current.ino() {
        return Ok(());
    }
    let disk = location
        .directory
        .join(file_path.file_name().expect("receipt name"));
    if receipt.compacted {
        // An interrupted move may have left a full disk copy before the
        // daemon successfully compacted the authoritative legacy file.
        return remove(&disk);
    }
    // Old writers do not know the gate, so only move their receipts once the
    // exact helper has exited. Copy before unlink, including after a retry.
    save(&disk, &bytes)?;
    remove(file_path)
}

fn matches_path(receipt: &Receipt, file_path: &Path, boot: &BootId) -> Result<bool, String> {
    let record = &receipt.identity.record;
    let exact = path(record)?;
    Ok(record.kind == Kind::Native
        && record.boot == *boot
        && receipt.proof.boot_id == *boot
        && receipt.proof.is_complete()
        && (file_path == exact || file_path == exact.with_extension("final-spared")))
}

pub fn collect(proof: &HostSessionProof) -> Result<(), String> {
    let runtime = registry::directory(Kind::Native)?;
    if !existing_runtime(&runtime)? {
        return Ok(());
    }
    sweep_temporary(&runtime, &runtime)?;
    let Some(location) = read_location(&runtime, &proof.boot_id)? else {
        return Ok(());
    };
    validate_location(&location)?;
    sweep_temporary(&runtime, &location.directory)?;
    sweep_previous_boots(&location, &proof.boot_id)?;
    if location.writer.as_ref() == Some(proof) {
        migrate_legacy(&location, &runtime, &proof.boot_id)?;
    }
    Ok(())
}
