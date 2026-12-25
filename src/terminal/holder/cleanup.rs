//! Same-boot proof that an exact terminal root/PTY owner was explicitly released.
//! Active close first stops its inspected process family; natural completion
//! requires root exit and PTY drain. Neither case claims ownership of previously
//! disowned processes outside that terminal family. Native provider holders
//! independently require ECHILD for their provider/tool descendants.
//! Recipes remain in holder memory; only authenticated lineage digests persist.
use super::Record;
#[cfg(any(feature = "host", test, feature = "test-support"))]
use super::Recovery;
#[cfg(feature = "host")]
use crate::model::HostSessionProof;
use crate::{daemon::holder_registry::Kind, model::TerminalSession};
use serde::{Deserialize, Serialize};
#[cfg(feature = "host")]
use std::os::unix::fs::FileTypeExt;
#[cfg(any(feature = "host", test, feature = "test-support"))]
use std::os::unix::fs::OpenOptionsExt;
use std::{
    fs,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize)]
struct Receipt {
    record: Record,
    sources: Vec<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history: Option<crate::upgrade::handoff::TerminalHistory>,
}

/// What names `source` in a receipt that a service of another version reads.
/// A field added to [`TerminalSession`] or its launch is left out of its text
/// while it's empty, or no two versions agree on this.
pub(super) fn digest(source: &TerminalSession) -> Result<[u8; 32], String> {
    use sha2::{Digest, Sha256};
    let mut source = source.clone();
    let proof = source
        .continuity
        .live_proof()
        .ok_or("Terminal close source has no ownership proof")?;
    if !proof.is_complete() {
        return Err("Terminal close source has incomplete ownership proof".into());
    }
    // These are projection/observation fields, not the immutable worker owner.
    source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: proof.host_session_id,
        boot_id: proof.boot_id,
        host_incarnation: proof.host_incarnation,
    };
    source.resume_hint = None;
    Ok(Sha256::digest(serde_json::to_vec(&source).map_err(|e| e.to_string())?).into())
}

fn receipt_path(directory: &Path, record: &Record) -> PathBuf {
    directory.join(format!(
        "{}-{}-{}.closed",
        record.terminal, record.holder.pid, record.holder.start
    ))
}

#[cfg(feature = "host")]
pub fn publish(record: &Record, recovery: &Recovery) -> Result<(), String> {
    let directory = super::directory()?;
    publish_in(&directory, record, recovery)
}

#[cfg(any(feature = "host", test, feature = "test-support"))]
pub fn publish_in(directory: &Path, record: &Record, recovery: &Recovery) -> Result<(), String> {
    if record.root.is_current() {
        return Err("Terminal root has not been reaped".into());
    }
    recovery.validate(&record.boot, record.terminal)?;
    let receipt = Receipt {
        record: record.clone(),
        sources: recovery
            .previous_sources
            .iter()
            .chain(std::iter::once(&recovery.source))
            .map(digest)
            .collect::<Result<_, _>>()?,
        history: recovery.archived_history.clone(),
    };
    let destination = receipt_path(directory, record);
    let temporary = directory.join(format!(".cleanup-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&temporary)
            .map_err(|e| e.to_string())?;
        serde_json::to_writer(&mut file, &receipt).map_err(|e| e.to_string())?;
        // Readers require the current boot. Atomic rename publishes the
        // whole receipt in this boot without making holder exit wait for disk.
        fs::rename(&temporary, &destination).map_err(|e| e.to_string())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

/// Whether a verified same-boot holder cleanup receipt beside `socket` proves
/// `source` was already released by its terminal holder.
pub fn has_verified_closed_receipt_for_socket(
    socket: &Path,
    source: &TerminalSession,
    current_boot: &crate::model::BootId,
    allow_completed_without_proof: bool,
) -> Result<bool, String> {
    let Some(runtime_directory) = socket.parent() else {
        return Ok(false);
    };
    let directory = crate::daemon::holder_registry::directory_in(runtime_directory, Kind::Terminal);
    has_verified_closed_receipt_in(
        &directory,
        source,
        current_boot,
        allow_completed_without_proof,
    )
}

/// Whether a verified same-boot `.closed` receipt in `directory` proves that
/// `source`'s terminal holder already reaped its root, exited, and retired its
/// discovery record.
///
/// When `source` carries a live proof, its exact digest must appear in the
/// receipt's authenticated source list (or archived history) and its boot ID
/// must equal `current_boot`. When `source` has no live proof (an already-ended
/// descriptor), `allow_completed_without_proof` permits matching by exact
/// terminal ID, application, supported version, same boot, exited holder,
/// reaped root, and absent discovery record.
pub fn has_verified_closed_receipt_in(
    directory: &Path,
    source: &TerminalSession,
    current_boot: &crate::model::BootId,
    allow_completed_without_proof: bool,
) -> Result<bool, String> {
    let expected_digest = match source.continuity.live_proof() {
        Some(proof) => {
            if !proof.is_complete() || proof.boot_id != *current_boot {
                return Ok(false);
            }
            Some(digest(source)?)
        }
        None if allow_completed_without_proof => None,
        None => return Ok(false),
    };
    crate::secure_file::reject_symlink_components(directory).map_err(|e| e.to_string())?;
    let metadata = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.to_string()),
    };
    if !metadata.is_dir()
        || metadata.uid() != crate::daemon::current_uid()
        || metadata.mode() & 0o077 != 0
    {
        return Err("Unsafe terminal holder directory".into());
    }
    let discovery = super::socket(directory, source.id).with_extension("json");
    match fs::symlink_metadata(&discovery) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => return Ok(false),
        Err(error) => return Err(error.to_string()),
    }
    const MAX_MATCHING_RECEIPTS: usize = 64;
    let prefix = format!("{}-", source.id);
    let entries = fs::read_dir(directory).map_err(|e| e.to_string())?;
    let mut checked = 0usize;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name
            .strip_prefix(&prefix)
            .and_then(|rest| rest.strip_suffix(".closed"))
        else {
            continue;
        };
        let Some((pid, start)) = rest.split_once('-') else {
            continue;
        };
        if pid.parse::<i32>().is_err() || start.parse::<u64>().is_err() {
            continue;
        }
        checked += 1;
        if checked > MAX_MATCHING_RECEIPTS {
            break;
        }
        let path = entry.path();
        let file = match crate::secure_file::open_existing_private_file_readonly(&path) {
            Ok(file) => file,
            Err(_) => continue,
        };
        let mut bytes = Vec::new();
        if file.take(256 * 1024 + 1).read_to_end(&mut bytes).is_err() || bytes.len() > 256 * 1024 {
            continue;
        }
        let Ok(receipt) = serde_json::from_slice::<Receipt>(&bytes) else {
            continue;
        };
        let released = receipt_path(directory, &receipt.record) == path
            && receipt.record.terminal == source.id
            && receipt.record.kind == Kind::Terminal
            && matches!(receipt.record.version, 4 | 5)
            && receipt.record.application == crate::instance::APPLICATION_ID
            && receipt.record.boot == *current_boot
            && receipt.record.holder.pid > 0
            && receipt.record.root.pid > 0
            && !receipt.sources.is_empty()
            && holder_exited(&receipt.record.holder).unwrap_or(false)
            && receipt.record.root.is_gone();
        if !released {
            continue;
        }
        let Some(expected_digest) = expected_digest else {
            return Ok(true);
        };
        if receipt_matches_source(&receipt, expected_digest).unwrap_or(false) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn receipt_matches_source(receipt: &Receipt, expected_digest: [u8; 32]) -> Result<bool, String> {
    if receipt.sources.contains(&expected_digest) {
        return Ok(true);
    }
    #[cfg(feature = "host")]
    let fallback = if receipt.history.is_none() {
        match receipt.sources.last() {
            Some(&owner) => {
                crate::upgrade::handoff::Store::read_holder_lineage_binding(&receipt.record, owner)?
                    .flatten()
            }
            None => None,
        }
    } else {
        None
    };
    #[cfg(feature = "host")]
    let history = receipt.history.as_ref().or(fallback.as_ref());
    #[cfg(not(feature = "host"))]
    let history = receipt.history.as_ref();
    let Some(history) = history else {
        return Ok(false);
    };
    let Some(store) = crate::upgrade::handoff::Store::observe_existing()? else {
        return Ok(false);
    };
    let (issued, _) = store.read_terminal_history(history)?;
    for descriptor in issued {
        if descriptor.id == receipt.record.terminal && digest(&descriptor)? == expected_digest {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(feature = "host")]
pub fn authorize(proof: &HostSessionProof) -> Result<(), String> {
    let paths = crate::daemon::RuntimePaths::discover().map_err(|e| e.to_string())?;
    if crate::daemon::lease_owner(&paths.lock, proof).map_err(|e| e.to_string())?
        != std::process::id()
    {
        return Err("Terminal cleanup caller does not own the daemon lease".into());
    }
    Ok(())
}

/// The resident worker proved the exact holder and its terminal family gone.
/// Remove its discovery under the current lease, leaving any replacement's
/// socket and record alone. This produces no durable close receipt.
#[cfg(feature = "host")]
pub fn retire_lost_discovery(expected: &Record, proof: &HostSessionProof) -> Result<(), String> {
    use crate::daemon::holder_registry as registry;
    authorize(proof)?;
    let directory = super::directory()?;
    let socket = super::socket(&directory, expected.terminal);
    let record = || registry::execution_record(&socket).map_err(|error| error.to_string());
    let changed = || "The terminal holder's discovery changed during cleanup".to_owned();
    match record()? {
        None => return Ok(()),
        Some(current) if &current == expected => {}
        _ => return Err(changed()),
    }
    match fs::symlink_metadata(&socket) {
        Ok(entry) if entry.file_type().is_socket() => {
            let live = registry::with_socket_address(&socket, |address| {
                match crate::agent::observe::socket::connect(address, entry.dev(), entry.ino()) {
                    Ok(_) => Ok(true),
                    Err(error) if error.not_listening => Ok(false),
                    Err(error) => Err(std::io::Error::other(String::from(error))),
                }
            })
            .map_err(|error| error.to_string())?;
            if live
                || record()?.as_ref() != Some(expected)
                || !fs::symlink_metadata(&socket).is_ok_and(|current| {
                    current.dev() == entry.dev() && current.ino() == entry.ino()
                })
            {
                return Err(changed());
            }
            fs::remove_file(&socket).map_err(|error| error.to_string())?;
        }
        Ok(_) => return Err(changed()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    expected
        .remove_record(&directory)
        .map_err(|error| error.to_string())
}

/// Absence is not a receipt. A new daemon must present an exact authenticated
/// source alias and own this installation's current exclusive lease.
#[cfg(all(feature = "host", any(test, feature = "test-support")))]
pub fn confirmed(
    source: &TerminalSession,
    expected: &Record,
    proof: &HostSessionProof,
) -> Result<bool, String> {
    if source.id != expected.terminal {
        return Ok(false);
    }
    confirmed_with_role(source, expected, proof, None)
}

/// The worker retains this exact-record capability from live authenticated
/// adoption; public source descriptors alone cannot authorize another role.
#[cfg(feature = "host")]
pub fn confirmed_with_role(
    source: &TerminalSession,
    expected: &Record,
    proof: &HostSessionProof,
    role: Option<&crate::daemon::holder_registry::OriginalRole>,
) -> Result<bool, String> {
    if source.id != expected.terminal {
        return Ok(false);
    }
    confirmed_receipt(expected, proof, Some(digest(source)?), role)
}

/// Used only when another authenticated owner (the native holder) retained this
/// exact private Record. Public terminal IDs or launch recipes are insufficient.
#[cfg(all(feature = "host", any(test, feature = "test-support")))]
pub fn confirmed_owner(expected: &Record, proof: &HostSessionProof) -> Result<bool, String> {
    confirmed_receipt(expected, proof, None, None)
}

#[cfg(feature = "host")]
fn authorized_expected(
    expected: &Record,
    proof: &HostSessionProof,
    role: Option<&crate::daemon::holder_registry::OriginalRole>,
) -> bool {
    authorized_expected_with(
        expected,
        proof,
        crate::instance::APPLICATION_ID,
        role.is_some_and(|role| role.matches(expected, proof)),
    )
}

#[cfg(feature = "host")]
fn authorized_expected_with(
    expected: &Record,
    proof: &HostSessionProof,
    current_application: &str,
    role_matches: bool,
) -> bool {
    expected.kind == Kind::Terminal
        && matches!(expected.version, 4 | 5)
        && expected.boot == proof.boot_id
        && (expected.application == current_application || role_matches)
}

/// If `<id>.json` still names the exact dead `expected` holder (for example
/// when the holder was killed between `Report::Exited` or `cleanup::publish`
/// and `residence.retire`), safely retire its stopped socket and discovery
/// record. Returns `Ok(true)` once no discovery record blocks `expected`,
/// `Ok(false)` if another holder or a live process/socket still holds
/// discovery, and `Err` on unsafe discovery or I/O errors.
#[cfg(feature = "host")]
fn retire_dead_expected_discovery(directory: &Path, expected: &Record) -> Result<bool, String> {
    retire_dead_expected_discovery_with_hooks(directory, expected, || {}, || {})
}

#[cfg(feature = "host")]
fn retire_dead_expected_discovery_with_hooks(
    directory: &Path,
    expected: &Record,
    before_socket_unlink: impl FnOnce(),
    before_record_unlink: impl FnOnce(),
) -> Result<bool, String> {
    use crate::daemon::holder_registry::{self as registry, EntryMatch, SocketProbe};
    use crate::fs_safety::Root;

    let socket = super::socket(directory, expected.terminal);
    let Some((current, record_device, record_inode)) =
        registry::recovery_candidate_with_identity(&socket, Kind::Terminal)?
    else {
        return Ok(true);
    };
    if current != *expected {
        return Ok(false);
    }
    if !holder_exited(&expected.holder)? || !expected.root.is_gone() {
        return Ok(false);
    }
    let root = match Root::open_local(directory) {
        Ok(root) => root,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error.to_string()),
    };
    let record_name = format!("{}.json", expected.terminal);
    let socket_name = expected.terminal.to_string();
    let record_state = || {
        registry::check_record_entry(&root, &record_name, record_device, record_inode)
            .map_err(|error| error.to_string())
    };
    match record_state()? {
        EntryMatch::Same => {}
        EntryMatch::Absent => return Ok(true),
        EntryMatch::Changed => return Ok(false),
    }
    if let Some(entry) =
        registry::stat_entry(&root, &socket_name).map_err(|error| error.to_string())?
    {
        if !entry.is_socket || entry.uid != crate::daemon::current_uid() {
            return Ok(false);
        }
        let (socket_device, socket_inode) = (entry.device, entry.inode);
        let probe = registry::with_socket_address(&socket, move |address| {
            match crate::agent::observe::socket::connect(address, socket_device, socket_inode) {
                Ok(_) => Ok(SocketProbe::Live),
                Err(error) if error.not_listening => Ok(SocketProbe::Stopped),
                Err(error) => Ok(SocketProbe::Failed(String::from(error))),
            }
        })
        .map_err(|error| error.to_string())?;
        let unlink_socket = match probe {
            SocketProbe::Live => return Ok(false),
            SocketProbe::Stopped => true,
            SocketProbe::Failed(message) => {
                match registry::check_socket_entry(&root, &socket_name, socket_device, socket_inode)
                    .map_err(|error| error.to_string())?
                {
                    EntryMatch::Absent => false,
                    EntryMatch::Changed => return Ok(false),
                    EntryMatch::Same => return Err(message),
                }
            }
        };
        if unlink_socket {
            before_socket_unlink();
            match record_state()? {
                EntryMatch::Same => {}
                EntryMatch::Absent => {
                    return Ok(registry::recovery_candidate(&socket, Kind::Terminal)?.is_none());
                }
                EntryMatch::Changed => return Ok(false),
            }
            match registry::check_socket_entry(&root, &socket_name, socket_device, socket_inode)
                .map_err(|error| error.to_string())?
            {
                EntryMatch::Same => match registry::unlink_entry(&root, &socket_name) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.to_string()),
                },
                EntryMatch::Absent => {}
                EntryMatch::Changed => return Ok(false),
            }
        }
    }
    before_record_unlink();
    match record_state()? {
        EntryMatch::Same => {}
        EntryMatch::Absent => return Ok(true),
        EntryMatch::Changed => return Ok(false),
    }
    let Some((verified, verified_device, verified_inode)) =
        registry::recovery_candidate_with_identity(&socket, Kind::Terminal)?
    else {
        return Ok(true);
    };
    if verified != *expected || verified_device != record_device || verified_inode != record_inode {
        return Ok(false);
    }
    expected
        .remove_record_matching(&root, record_device, record_inode)
        .map_err(|error| error.to_string())?;
    Ok(registry::recovery_candidate(&socket, Kind::Terminal)?.is_none())
}

/// The exact pinned holder exited and its terminal cleanup finished, yet no
/// close receipt exists on disk. Once any stale discovery left by that exact
/// dead holder is retired (without touching a live holder or successor), no
/// receipt file exists, and both the holder and original PTY root are gone,
/// the dead holder can never publish a receipt, so retirement is settled. A
/// present (but mismatched or obstructed) receipt or another holder's
/// discovery still refuses.
#[cfg(feature = "host")]
pub fn dead_holder_missing_receipt_settled(
    expected: &Record,
    proof: &HostSessionProof,
    role: Option<&crate::daemon::holder_registry::OriginalRole>,
) -> Result<bool, String> {
    authorize(proof)?;
    if !authorized_expected(expected, proof, role) {
        return Ok(false);
    }
    let directory = super::directory()?;
    if !retire_dead_expected_discovery(&directory, expected)? {
        return Ok(false);
    }
    let path = receipt_path(&directory, expected);
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => return Ok(false),
        Err(error) => return Err(error.to_string()),
    }
    Ok(holder_exited(&expected.holder)? && expected.root.is_gone())
}

/// The parent native holder authenticated this exact paired Record. Its
/// retained role capability remains necessary even after the terminal exits.
#[cfg(feature = "host")]
pub fn confirmed_owner_with_role(
    expected: &Record,
    proof: &HostSessionProof,
    role: Option<&crate::daemon::holder_registry::OriginalRole>,
) -> Result<bool, String> {
    confirmed_receipt(expected, proof, None, role)
}

/// Whether this exact owner released its terminal: its receipt says so, or it
/// was killed before it could write one and never will.
#[cfg(feature = "host")]
pub fn proved_released(
    expected: &Record,
    proof: &HostSessionProof,
    role: Option<&crate::daemon::holder_registry::OriginalRole>,
) -> Result<bool, String> {
    Ok(confirmed_owner_with_role(expected, proof, role)?
        || dead_holder_missing_receipt_settled(expected, proof, role)?)
}

#[cfg(feature = "host")]
fn confirmed_receipt(
    expected: &Record,
    proof: &HostSessionProof,
    source: Option<[u8; 32]>,
    role: Option<&crate::daemon::holder_registry::OriginalRole>,
) -> Result<bool, String> {
    authorize(proof)?;
    if !authorized_expected(expected, proof, role) {
        return Ok(false);
    }
    let directory = super::directory()?;
    if !retire_dead_expected_discovery(&directory, expected)? {
        return Ok(false);
    }
    let path = receipt_path(&directory, expected);
    let file = match crate::secure_file::open_existing_private_file(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.to_string()),
    };
    let mut bytes = Vec::new();
    file.take(256 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 256 * 1024 {
        return Err("Terminal close receipt is oversized".into());
    }
    let receipt: Receipt = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let released = receipt.record == *expected
        && authorized_expected(&receipt.record, proof, role)
        && holder_exited(&receipt.record.holder)?
        && receipt.record.root.is_gone();
    if !released {
        return Ok(false);
    }
    let Some(source) = source else {
        return Ok(true);
    };
    if receipt.sources.contains(&source) {
        return Ok(true);
    }
    let history = match receipt.history {
        Some(history) => Some(history),
        None => match receipt.sources.last() {
            Some(&owner) => {
                crate::upgrade::handoff::Store::read_holder_lineage_binding(expected, owner)?
                    .flatten()
            }
            None => None,
        },
    };
    let Some(history) = history else {
        return Ok(false);
    };
    let store = crate::upgrade::handoff::Store::observe_existing()?
        .ok_or("The terminal close receipt's lineage store is missing")?;
    let (issued, _) = store.read_terminal_history(&history)?;
    for descriptor in issued {
        if descriptor.id == expected.terminal && digest(&descriptor)? == source {
            return Ok(true);
        }
    }
    Ok(false)
}

/// An orphan holder may remain a zombie until its new parent reaps it. Its
/// exact identity still exists in /proc, but it can no longer own the socket.
/// Keep this distinct from the root's stronger requirement to have been reaped.
#[cfg(target_os = "linux")]
fn holder_exited(holder: &crate::daemon::holder_registry::Process) -> Result<bool, String> {
    let stat = match fs::read(format!("/proc/{}/stat", holder.pid))
        .map_err(crate::daemon::holder_registry::exited_as_absent)
    {
        Ok(stat) => stat,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error.to_string()),
    };
    let (_, start) = crate::model::agent_recovery::process_identity(&stat)
        .ok_or("Invalid terminal holder process identity")?;
    let state = stat
        .iter()
        .rposition(|byte| *byte == b')')
        .and_then(|end| {
            stat[end + 1..]
                .iter()
                .find(|byte| !byte.is_ascii_whitespace())
        })
        .copied()
        .ok_or("Invalid terminal holder process state")?;
    Ok(start != holder.start || matches!(state, b'Z' | b'X'))
}

#[cfg(target_os = "macos")]
fn holder_exited(holder: &crate::daemon::holder_registry::Process) -> Result<bool, String> {
    let pid = u32::try_from(holder.pid).map_err(|_| "Invalid terminal holder process identity")?;
    crate::pinned_process::exited_since(pid, holder.start).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "host")]
    #[test]
    fn proved_receipts_accept_supported_versions_and_preserve_exact_ownership_checks() {
        use crate::daemon::{HostLease, RuntimePaths, holder_registry::Process};
        use std::{
            fs::File,
            io::Write,
            os::unix::fs::PermissionsExt,
            process::{Child, Command, Stdio},
            time::{Duration, Instant},
        };
        const CHILD: &str = "CAGENTS_CLEANUP_RECEIPT_VERSION_CHILD";
        const NAME: &str = "terminal::holder::cleanup::tests::proved_receipts_accept_supported_versions_and_preserve_exact_ownership_checks";
        if std::env::var_os(CHILD).is_none() {
            let private = tempfile::Builder::new().prefix("cr-").tempdir().unwrap();
            fs::set_permissions(private.path(), fs::Permissions::from_mode(0o700)).unwrap();
            let log = File::create(private.path().join("child.log")).unwrap();
            // Inherit caller authority and HOME unchanged. Only the private
            // fixture runtime and TMPDIR differ in this exact self-child.
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env("XDG_RUNTIME_DIR", private.path())
                .env("TMPDIR", private.path())
                .stdout(Stdio::from(log.try_clone().unwrap()))
                .stderr(Stdio::from(log))
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                if Instant::now() >= deadline {
                    // Failure-only cleanup uses this actual owned Child.
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "receipt child timed out; evidence: {}",
                        private.keep().display()
                    );
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            let output = fs::read_to_string(private.path().join("child.log")).unwrap();
            print!("{output}");
            assert!(
                status.success(),
                "receipt child failed ({status}); evidence: {}",
                private.keep().display()
            );
            assert!(
                output.contains("1 passed; 0 failed"),
                "exact child did not execute one test"
            );
            return;
        }

        // Hold two real processes alive until their identities have been
        // captured. Normal release and wait establish exited/reaped controls;
        // this does not pretend these fixture children are actual PTY holders.
        struct Held(Child, Process);
        impl Held {
            fn start() -> Self {
                let child = Command::new("/bin/sh")
                    .args(["-c", "read release"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                let identity = Process::read(child.id() as i32).unwrap();
                Self(child, identity)
            }
            fn finish(&mut self) {
                self.0
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(b"release\n")
                    .unwrap();
                assert!(self.0.wait().unwrap().success());
                assert!(
                    !self.1.is_current(),
                    "original child must actually be reaped"
                );
            }
        }
        impl Drop for Held {
            fn drop(&mut self) {
                if !matches!(self.0.try_wait(), Ok(Some(_))) {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }
        }
        let proof = HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("receipt-version-owner"),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: crate::model::HostIncarnation::new(uuid::Uuid::new_v4().to_string()),
        };
        let paths = RuntimePaths::discover().unwrap();
        let lease = HostLease::acquire(&paths, &proof).unwrap();
        let directory = super::super::directory().unwrap();
        fs::create_dir(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        let source = TerminalSession {
            id: crate::model::TerminalId::new(),
            launch: crate::model::LaunchRecipe::shell("/".into()).unwrap(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::DetachedSameBoot {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            },
        };
        let recovery = Recovery {
            source: source.clone(),
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            options: crate::terminal::TerminalSpawnOptions::default(),
            execution_environment: None,
            execution_recipe: None,
            archived_history: None,
            launched_ceiling: None,
        };
        let mut root = Held::start();
        let mut holder = Held::start();
        let mut record = Record {
            version: 5,
            build: None,
            kind: Kind::Terminal,
            application: crate::instance::APPLICATION_ID.into(),
            boot: proof.boot_id.clone(),
            terminal: source.id,
            holder: holder.1.clone(),
            root: root.1.clone(),
        };
        assert!(
            publish(&record, &recovery).is_err(),
            "a live root cannot produce a receipt"
        );
        root.finish();
        publish(&record, &recovery).unwrap();
        assert!(
            !confirmed(&source, &record, &proof).unwrap(),
            "a receipt cannot certify a live holder"
        );
        holder.finish();
        let path = receipt_path(&directory, &record);
        let initial = crate::secure_file::open_existing_private_file(&path).unwrap();
        assert_eq!(initial.metadata().unwrap().mode() & 0o777, 0o600);
        for (version, accepted) in [(4, true), (5, true), (3, false), (6, false)] {
            record.version = version;
            publish(&record, &recovery).unwrap();
            assert_eq!(
                confirmed(&source, &record, &proof).unwrap(),
                accepted,
                "actual written receipt version {version}"
            );
        }
        assert_eq!(
            serde_json::from_reader::<_, Receipt>(initial)
                .unwrap()
                .record
                .version,
            5,
            "a reader that opened the receipt before replacement gets the original"
        );
        let mut prior_boot = record.clone();
        prior_boot.version = 5;
        prior_boot.boot = crate::model::BootId::new("different-boot");
        let mut prior_source = recovery.clone();
        let crate::model::TerminalContinuity::DetachedSameBoot { boot_id, .. } =
            &mut prior_source.source.continuity
        else {
            unreachable!("the source is detached");
        };
        boot_id.clone_from(&prior_boot.boot);
        publish(&prior_boot, &prior_source).unwrap();
        assert!(!confirmed(&prior_source.source, &prior_boot, &proof).unwrap());

        record.version = 5;
        publish(&record, &recovery).unwrap();
        let mut wrong_source = source.clone();
        wrong_source
            .launch
            .arguments
            .push("different-lineage".into());
        assert!(!confirmed(&wrong_source, &record, &proof).unwrap());
        let mut different = record.clone();
        different.version = 4;
        assert!(
            !confirmed(&source, &different, &proof).unwrap(),
            "supported versions are not interchangeable exact records"
        );
        different = record.clone();
        different.holder.start += 1;
        assert!(!confirmed(&source, &different, &proof).unwrap());
        different = record.clone();
        different.application.push_str(".other");
        assert!(!confirmed(&source, &different, &proof).unwrap());
        let mut wrong_proof = proof.clone();
        wrong_proof.host_incarnation = crate::model::HostIncarnation::new("not-the-lease-owner");
        assert!(confirmed(&source, &record, &wrong_proof).is_err());
        drop(lease);
        assert!(
            confirmed(&source, &record, &proof).is_err(),
            "an unlocked receipt alone is not authority"
        );
    }

    #[test]
    fn exited_holder_is_proven_before_its_parent_reaps_it() {
        use crate::daemon::holder_registry::Process;
        let current = Process::read(std::process::id() as i32).unwrap();
        assert!(!holder_exited(&current).unwrap());
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 0.05"])
            .spawn()
            .unwrap();
        let holder = Process::read(child.id() as i32).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !holder_exited(&holder).unwrap() {
            assert!(std::time::Instant::now() < deadline, "holder did not exit");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            holder.is_current(),
            "fixture must remain an unreaped zombie"
        );
        child.wait().unwrap();
        assert!(holder_exited(&holder).unwrap());
    }

    #[test]
    fn verified_closed_receipt_enforces_boot_source_process_and_discovery_checks() {
        use crate::daemon::holder_registry::Process;
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("holders");
        let current_boot = crate::daemon::read_boot_id().unwrap();
        let proof = crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("owner"),
            boot_id: current_boot.clone(),
            host_incarnation: crate::model::HostIncarnation::new("incarnation-1"),
        };
        let source = TerminalSession {
            id: crate::model::TerminalId::new(),
            launch: crate::model::LaunchRecipe::shell("/".into()).unwrap(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::DetachedSameBoot {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            },
        };
        // Absent directory returns false cleanly without creating anything.
        assert!(
            !has_verified_closed_receipt_in(&directory, &source, &current_boot, false).unwrap()
        );
        assert!(!directory.exists());

        crate::secure_file::prepare_private_directory(&directory).unwrap();
        let live_self = Process::read(std::process::id() as i32).unwrap();
        let exited_process = Process {
            pid: live_self.pid,
            start: live_self.start.wrapping_add(1),
        };
        let recovery = Recovery {
            source: source.clone(),
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            options: crate::terminal::TerminalSpawnOptions::default(),
            execution_environment: None,
            execution_recipe: None,
            archived_history: None,
            launched_ceiling: None,
        };
        let mut record = Record {
            version: 5,
            build: None,
            kind: Kind::Terminal,
            application: crate::instance::APPLICATION_ID.into(),
            boot: current_boot.clone(),
            terminal: source.id,
            holder: live_self,
            root: exited_process.clone(),
        };
        // Live holder is rejected even with a written receipt.
        publish_in(&directory, &record, &recovery).unwrap();
        assert!(
            !has_verified_closed_receipt_in(&directory, &source, &current_boot, false).unwrap()
        );
        fs::remove_file(receipt_path(&directory, &record)).unwrap();

        // Exited holder + reaped root + exact source digest is verified.
        record.holder = exited_process;
        publish_in(&directory, &record, &recovery).unwrap();
        assert!(has_verified_closed_receipt_in(&directory, &source, &current_boot, false).unwrap());

        // Wrong source digest is rejected.
        let mut altered = source.clone();
        altered.launch.arguments.push("other".into());
        assert!(
            !has_verified_closed_receipt_in(&directory, &altered, &current_boot, false).unwrap()
        );

        // Wrong boot is rejected.
        let other_boot = crate::model::BootId::new("other-boot");
        assert!(!has_verified_closed_receipt_in(&directory, &source, &other_boot, false).unwrap());

        // An Exited source (no live proof) matches only when explicitly allowed.
        let mut ended = source.clone();
        ended.continuity = crate::model::TerminalContinuity::Exited {
            last_exit: crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        };
        assert!(!has_verified_closed_receipt_in(&directory, &ended, &current_boot, false).unwrap());
        assert!(has_verified_closed_receipt_in(&directory, &ended, &current_boot, true).unwrap());

        // A receipt with empty sources is rejected even for an Exited source.
        let path = receipt_path(&directory, &record);
        let original_bytes = fs::read(&path).unwrap();
        let mut parsed: serde_json::Value = serde_json::from_slice(&original_bytes).unwrap();
        parsed["sources"] = serde_json::json!([]);
        fs::write(&path, serde_json::to_vec(&parsed).unwrap()).unwrap();
        assert!(!has_verified_closed_receipt_in(&directory, &ended, &current_boot, true).unwrap());
        fs::write(&path, original_bytes).unwrap();
        assert!(has_verified_closed_receipt_in(&directory, &ended, &current_boot, true).unwrap());

        // Presence of a `<id>.json` discovery record invalidates the receipt.
        record.create(&directory).unwrap();
        assert!(
            !has_verified_closed_receipt_in(&directory, &source, &current_boot, false).unwrap()
        );
        fs::remove_file(super::super::socket(&directory, source.id).with_extension("json"))
            .unwrap();
        assert!(has_verified_closed_receipt_in(&directory, &source, &current_boot, false).unwrap());

        // Unsafe directory permissions fail closed.
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(has_verified_closed_receipt_in(&directory, &source, &current_boot, false).is_err());
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[cfg(feature = "host")]
    #[test]
    fn authorized_expected_enforces_application_and_original_role() {
        use crate::daemon::holder_registry::{OriginalRole, Process};

        let boot = crate::daemon::read_boot_id().unwrap();
        let proof = HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("auth-owner"),
            boot_id: boot.clone(),
            host_incarnation: crate::model::HostIncarnation::new("incarnation-1"),
        };
        let mut expected = Record {
            version: 5,
            build: None,
            kind: Kind::Terminal,
            application: crate::instance::APPLICATION_ID.into(),
            boot,
            terminal: crate::model::TerminalId::new(),
            holder: Process {
                pid: i32::MAX,
                start: 1,
            },
            root: Process {
                pid: i32::MAX - 1,
                start: 1,
            },
        };
        assert!(authorized_expected(&expected, &proof, None));
        expected.version = 4;
        assert!(authorized_expected(&expected, &proof, None));

        for invalid_version in [3, 6] {
            let mut wrong = expected.clone();
            wrong.version = invalid_version;
            assert!(!authorized_expected(&wrong, &proof, None));
        }
        let mut wrong_kind = expected.clone();
        wrong_kind.kind = Kind::Native;
        assert!(!authorized_expected(&wrong_kind, &proof, None));

        let mut wrong_boot = expected.clone();
        wrong_boot.boot = crate::model::BootId::new("other-boot");
        assert!(!authorized_expected(&wrong_boot, &proof, None));

        let mut wrong_app = expected.clone();
        wrong_app.application = "another.application".into();
        assert!(!authorized_expected(&wrong_app, &proof, None));

        // Cross-role production pair requires a matching `OriginalRole`.
        let mut cross_role = expected;
        cross_role.application = "dev.cagents.Cagents.Browserless".into();
        let role = OriginalRole::for_test(
            cross_role.clone(),
            proof.clone(),
            proof.clone(),
            "dev.cagents.Cagents",
        );
        assert!(!authorized_expected_with(
            &cross_role,
            &proof,
            "dev.cagents.Cagents",
            false,
        ));
        assert!(authorized_expected_with(
            &cross_role,
            &proof,
            "dev.cagents.Cagents",
            role.matches_for_application(&cross_role, &proof, "dev.cagents.Cagents"),
        ));
        let mut altered_record = cross_role.clone();
        altered_record.holder.start += 1;
        assert!(!authorized_expected_with(
            &altered_record,
            &proof,
            "dev.cagents.Cagents",
            role.matches_for_application(&altered_record, &proof, "dev.cagents.Cagents"),
        ));
        let mut other_proof = proof.clone();
        other_proof.host_incarnation = crate::model::HostIncarnation::new("other-daemon");
        assert!(!authorized_expected_with(
            &cross_role,
            &other_proof,
            "dev.cagents.Cagents",
            role.matches_for_application(&cross_role, &other_proof, "dev.cagents.Cagents"),
        ));
        if crate::instance::IS_DEVELOPMENT {
            assert!(!authorized_expected(&cross_role, &proof, Some(&role)));
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn retire_dead_expected_discovery_guards_live_processes_listeners_and_replacements() {
        use crate::daemon::holder_registry::{self as registry, Process};

        let root = crate::test_fixture::tempdir_with_prefix("retire-dead-").unwrap();
        let directory = root.path();
        crate::secure_file::prepare_private_directory(directory).unwrap();

        let boot = crate::daemon::read_boot_id().unwrap();
        let live_self = Process::read(std::process::id() as i32).unwrap();
        let dead_holder = Process {
            pid: live_self.pid,
            start: live_self.start.wrapping_add(1),
        };
        let dead_root = Process {
            pid: live_self.pid,
            start: live_self.start.wrapping_add(2),
        };
        let expected = Record {
            version: 5,
            build: None,
            kind: Kind::Terminal,
            application: crate::instance::APPLICATION_ID.into(),
            boot,
            terminal: crate::model::TerminalId::new(),
            holder: dead_holder,
            root: dead_root,
        };
        let socket = super::super::socket(directory, expected.terminal);
        let record_path = socket.with_extension("json");

        // Absent discovery is already clear.
        assert!(retire_dead_expected_discovery(directory, &expected).unwrap());

        // Live holder refuses retirement.
        let mut live_holder_record = expected.clone();
        live_holder_record.holder = live_self.clone();
        live_holder_record.create(directory).unwrap();
        assert!(!retire_dead_expected_discovery(directory, &live_holder_record).unwrap());
        assert!(record_path.exists());
        fs::remove_file(&record_path).unwrap();

        // Live root refuses retirement.
        let mut live_root_record = expected.clone();
        live_root_record.root = live_self;
        live_root_record.create(directory).unwrap();
        assert!(!retire_dead_expected_discovery(directory, &live_root_record).unwrap());
        assert!(record_path.exists());
        fs::remove_file(&record_path).unwrap();

        // Mismatched discovery record (`current != *expected`) refuses retirement.
        let mut successor = expected.clone();
        successor.holder.start = successor.holder.start.wrapping_add(10);
        successor.create(directory).unwrap();
        crate::daemon::shut_down_test_listener(registry::bind(&socket).unwrap());
        assert!(!retire_dead_expected_discovery(directory, &expected).unwrap());
        assert!(record_path.exists());
        assert!(socket.exists());
        fs::remove_file(&socket).unwrap();
        fs::remove_file(&record_path).unwrap();

        // Live listener on the socket refuses retirement of both socket and record.
        expected.create(directory).unwrap();
        let listener = registry::bind(&socket).unwrap();
        assert!(!retire_dead_expected_discovery(directory, &expected).unwrap());
        assert!(socket.exists());
        assert!(record_path.exists());
        crate::daemon::shut_down_test_listener(listener);

        // Socket replaced with a new inode before unlink is preserved.
        let parked_socket = directory.join("parked-socket");
        let mut replacement_listener = None;
        let retired = retire_dead_expected_discovery_with_hooks(
            directory,
            &expected,
            || {
                fs::rename(&socket, &parked_socket).unwrap();
                replacement_listener = Some(registry::bind(&socket).unwrap());
            },
            || panic!("record unlink must not run after socket replacement"),
        )
        .unwrap();
        assert!(!retired);
        assert!(socket.exists());
        assert!(record_path.exists());
        crate::daemon::shut_down_test_listener(replacement_listener.take().unwrap());
        fs::remove_file(&parked_socket).unwrap();

        // Discovery record replaced with a new inode before unlink is preserved.
        let parked_record = directory.join("parked-record");
        let retired = retire_dead_expected_discovery_with_hooks(
            directory,
            &expected,
            || {},
            || {
                fs::rename(&record_path, &parked_record).unwrap();
                successor.create(directory).unwrap();
            },
        )
        .unwrap();
        assert!(!retired);
        assert!(!socket.exists());
        assert_eq!(
            registry::recovery_candidate(&socket, Kind::Terminal).unwrap(),
            Some(successor)
        );
        fs::remove_file(&record_path).unwrap();
        fs::remove_file(&parked_record).unwrap();

        // Concurrent `<id>.json` retirement before socket unlink skips socket
        // unlink and settles as clear.
        expected.create(directory).unwrap();
        crate::daemon::shut_down_test_listener(registry::bind(&socket).unwrap());
        let retired = retire_dead_expected_discovery_with_hooks(
            directory,
            &expected,
            || {
                fs::remove_file(&record_path).unwrap();
            },
            || panic!("record unlink must not run after concurrent record retirement"),
        )
        .unwrap();
        assert!(retired);
        assert!(socket.exists());
        assert!(!record_path.exists());
        fs::remove_file(&socket).unwrap();

        // Concurrent `<id>.json` retirement before record unlink settles as clear.
        expected.create(directory).unwrap();
        crate::daemon::shut_down_test_listener(registry::bind(&socket).unwrap());
        let retired = retire_dead_expected_discovery_with_hooks(
            directory,
            &expected,
            || {},
            || {
                fs::remove_file(&record_path).unwrap();
            },
        )
        .unwrap();
        assert!(retired);
        assert!(!socket.exists());
        assert!(!record_path.exists());

        // Exact dead holder with stopped socket retires socket first, then record.
        expected.create(directory).unwrap();
        crate::daemon::shut_down_test_listener(registry::bind(&socket).unwrap());
        let mut saw_socket_phase = false;
        let mut saw_record_phase = false;
        let retired = retire_dead_expected_discovery_with_hooks(
            directory,
            &expected,
            || {
                saw_socket_phase = true;
                assert!(record_path.exists());
                assert!(socket.exists());
            },
            || {
                saw_record_phase = true;
                assert!(!socket.exists());
                assert!(record_path.exists());
            },
        )
        .unwrap();
        assert!(retired);
        assert!(saw_socket_phase && saw_record_phase);
        assert!(!socket.exists());
        assert!(!record_path.exists());
    }

    #[cfg(feature = "host")]
    #[test]
    fn dead_holder_settlement_recovers_stale_discovery_and_rejects_wrong_application() {
        use crate::daemon::{
            HostLease, RuntimePaths,
            holder_registry::{self as registry, Process},
        };
        use std::{
            fs::File,
            os::unix::fs::PermissionsExt,
            process::{Command, Stdio},
            time::{Duration, Instant},
        };
        const CHILD: &str = "CAGENTS_CLEANUP_DEAD_HOLDER_SETTLEMENT_CHILD";
        const NAME: &str = "terminal::holder::cleanup::tests::dead_holder_settlement_recovers_stale_discovery_and_rejects_wrong_application";
        if std::env::var_os(CHILD).is_none() {
            let private = tempfile::Builder::new().prefix("dh-").tempdir().unwrap();
            fs::set_permissions(private.path(), fs::Permissions::from_mode(0o700)).unwrap();
            let log = File::create(private.path().join("child.log")).unwrap();
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env("XDG_RUNTIME_DIR", private.path())
                .env("TMPDIR", private.path())
                .stdout(Stdio::from(log.try_clone().unwrap()))
                .stderr(Stdio::from(log))
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "settlement child timed out; evidence: {}",
                        private.keep().display()
                    );
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            let output = fs::read_to_string(private.path().join("child.log")).unwrap();
            print!("{output}");
            assert!(
                status.success(),
                "settlement child failed ({status}); evidence: {}",
                private.keep().display()
            );
            assert!(
                output.contains("1 passed; 0 failed"),
                "exact child did not execute one test"
            );
            return;
        }

        let proof = HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("dead-holder-settlement-owner"),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: crate::model::HostIncarnation::new(uuid::Uuid::new_v4().to_string()),
        };
        let paths = RuntimePaths::discover().unwrap();
        let _lease = HostLease::acquire(&paths, &proof).unwrap();
        let directory = super::super::directory().unwrap();
        crate::secure_file::prepare_private_directory(&directory).unwrap();

        let source = TerminalSession {
            id: crate::model::TerminalId::new(),
            launch: crate::model::LaunchRecipe::shell("/".into()).unwrap(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::DetachedSameBoot {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            },
        };
        let recovery = Recovery {
            source: source.clone(),
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            options: crate::terminal::TerminalSpawnOptions::default(),
            execution_environment: None,
            execution_recipe: None,
            archived_history: None,
            launched_ceiling: None,
        };
        let live_self = Process::read(std::process::id() as i32).unwrap();
        let dead_holder = Process {
            pid: live_self.pid,
            start: live_self.start.wrapping_add(1),
        };
        let dead_root = Process {
            pid: live_self.pid,
            start: live_self.start.wrapping_add(2),
        };
        let record = Record {
            version: 5,
            build: None,
            kind: Kind::Terminal,
            application: crate::instance::APPLICATION_ID.into(),
            boot: proof.boot_id.clone(),
            terminal: source.id,
            holder: dead_holder,
            root: dead_root,
        };
        let socket = super::super::socket(&directory, record.terminal);
        let discovery = socket.with_extension("json");

        // Crash window 1: holder stopped after `cleanup::publish` and before
        // `residence.retire()` leaves both a valid receipt and stale discovery.
        publish(&record, &recovery).unwrap();
        record.create(&directory).unwrap();
        crate::daemon::shut_down_test_listener(registry::bind(&socket).unwrap());
        assert!(confirmed_with_role(&source, &record, &proof, None).unwrap());
        assert!(!discovery.exists());
        assert!(!socket.exists());

        record.create(&directory).unwrap();
        crate::daemon::shut_down_test_listener(registry::bind(&socket).unwrap());
        assert!(proved_released(&record, &proof, None).unwrap());
        assert!(!discovery.exists());
        assert!(!socket.exists());

        // Crash window 2: holder stopped before `cleanup::publish` leaves no
        // receipt and stale discovery for the exact dead holder.
        fs::remove_file(receipt_path(&directory, &record)).unwrap();
        record.create(&directory).unwrap();
        crate::daemon::shut_down_test_listener(registry::bind(&socket).unwrap());
        assert!(dead_holder_missing_receipt_settled(&record, &proof, None).unwrap());
        assert!(!discovery.exists());
        assert!(!socket.exists());

        record.create(&directory).unwrap();
        crate::daemon::shut_down_test_listener(registry::bind(&socket).unwrap());
        assert!(proved_released(&record, &proof, None).unwrap());
        assert!(!discovery.exists());
        assert!(!socket.exists());

        // Cross-role check: foreign application without matching `OriginalRole`
        // is refused both when discovery exists (preserved) and when absent.
        let mut foreign = record;
        foreign.terminal = crate::model::TerminalId::new();
        foreign.application =
            if crate::instance::APPLICATION_ID == "dev.cagents.Cagents.Browserless" {
                "dev.cagents.Cagents"
            } else {
                "dev.cagents.Cagents.Browserless"
            }
            .into();
        let foreign_socket = super::super::socket(&directory, foreign.terminal);
        let foreign_discovery = foreign_socket.with_extension("json");
        foreign.create(&directory).unwrap();
        crate::daemon::shut_down_test_listener(registry::bind(&foreign_socket).unwrap());
        assert!(!dead_holder_missing_receipt_settled(&foreign, &proof, None).unwrap());
        assert!(!proved_released(&foreign, &proof, None).unwrap());
        assert!(foreign_discovery.exists());
        assert!(foreign_socket.exists());

        fs::remove_file(&foreign_socket).unwrap();
        fs::remove_file(&foreign_discovery).unwrap();
        assert!(!dead_holder_missing_receipt_settled(&foreign, &proof, None).unwrap());
        assert!(!proved_released(&foreign, &proof, None).unwrap());
    }
}
