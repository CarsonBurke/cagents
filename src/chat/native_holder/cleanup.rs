//! Exact cleanup evidence outlives a lost Release acknowledgment. It contains
//! process/lease identities only, never provider configuration or messages.

use std::{
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

use crate::{
    daemon::{
        holder_registry::{self as registry, Kind, Process, Record},
        owned_children::DetachedWork,
    },
    model::{HostSessionProof, TerminalId},
};

#[derive(Clone)]
pub struct Detached {
    pub record: Record,
    pub source: super::super::Session,
    pub proof: HostSessionProof,
    pub(crate) original_role: Option<registry::OriginalRole>,
    pub(super) server_process: Option<Process>,
    /// The receipt keeps its publishing lease; current cleanup authority is separate.
    pub(super) receipt_proof: HostSessionProof,
}

#[derive(Clone, Copy)]
pub(super) enum ReceiptKind {
    Exact,
    #[cfg(target_os = "macos")]
    Spared,
    #[cfg(target_os = "macos")]
    Update,
}

#[cfg(target_os = "macos")]
pub(super) const SCOPED_SPARE: &str = "native-scope-spare-1";

#[cfg(target_os = "macos")]
pub(super) const UPDATE_RELEASE: &str = "native-update-release-2";

#[cfg(target_os = "macos")]
pub(super) fn supports_scoped_spare(record: &Record) -> bool {
    supports_capability(record, SCOPED_SPARE)
}

#[cfg(target_os = "macos")]
pub(super) fn supports_capability(record: &Record, capability: &str) -> bool {
    record
        .build
        .as_ref()
        .is_some_and(|build| build.capabilities.iter().any(|item| item == capability))
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Receipt {
    record: Record,
    proof: HostSessionProof,
    #[serde(default)]
    sources: Vec<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    archive_head: Option<String>,
    #[serde(default)]
    paired_closed: bool,
    #[serde(default)]
    paired_holder: Option<Record>,
}

impl Receipt {
    fn recognizes(&self, digest: [u8; 32]) -> bool {
        if self.sources.contains(&digest) {
            return true;
        }
        self.archive_head.as_deref().is_some_and(|head| {
            let mut recognized = false;
            let read = crate::upgrade::handoff::Store::visit_native_sources(head, |source| {
                recognized = source.id == self.record.terminal
                    && source_digest(&source).is_ok_and(|issued| issued == digest);
                !recognized
            });
            read.is_ok() && recognized
        })
    }
}

pub(super) fn source_digest(source: &crate::chat::Session) -> Result<[u8; 32], String> {
    use sha2::{Digest, Sha256};
    Ok(Sha256::digest(serde_json::to_vec(source).map_err(|error| error.to_string())?).into())
}

fn path(terminal: TerminalId, holder: &Process, kind: ReceiptKind) -> Result<PathBuf, String> {
    let extension = match kind {
        ReceiptKind::Exact => "closed",
        #[cfg(target_os = "macos")]
        ReceiptKind::Spared => "spared",
        #[cfg(target_os = "macos")]
        ReceiptKind::Update => "update-release",
    };
    Ok(registry::directory(Kind::Native)?.join(format!(
        "{}-{}-{}.{extension}",
        terminal, holder.pid, holder.start
    )))
}

pub(super) fn publish(
    record: &Record,
    proof: &HostSessionProof,
    recovery: &super::Recovery,
    kind: ReceiptKind,
) -> Result<(), String> {
    let receipt = Receipt {
        record: record.clone(),
        proof: proof.clone(),
        sources: recovery
            .previous_sources
            .iter()
            .chain(std::iter::once(&recovery.source))
            .map(source_digest)
            .collect::<Result<_, _>>()?,
        archive_head: recovery.archive_head.clone(),
        paired_closed: recovery.source.terminal.is_none(),
        paired_holder: recovery.paired_holder.clone(),
    };
    let path = path(record.terminal, &record.holder, kind)?;
    save(&path, &receipt)
}

/// Publishes the receipt a holder of `record` writes as it closes `source`.
#[cfg(any(test, feature = "test-support"))]
pub fn publish_closed_source(
    record: &Record,
    proof: &HostSessionProof,
    source: &crate::chat::Session,
) -> Result<(), String> {
    let receipt = Receipt {
        record: record.clone(),
        proof: proof.clone(),
        sources: vec![source_digest(source)?],
        archive_head: None,
        paired_closed: source.terminal.is_none(),
        paired_holder: None,
    };
    save(
        &path(record.terminal, &record.holder, ReceiptKind::Exact)?,
        &receipt,
    )
}

fn save(path: &std::path::Path, receipt: &Receipt) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or("Native cleanup receipt has no directory")?;
    let temporary = parent.join(format!(".cleanup-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&temporary)
            .map_err(|error| error.to_string())?;
        serde_json::to_writer(&mut file, &receipt).map_err(|error| error.to_string())?;
        file.flush().map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
        fs::rename(&temporary, path).map_err(|error| error.to_string())?;
        fs::File::open(parent)
            .and_then(|file| file.sync_all())
            .map_err(|error| error.to_string())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

impl Detached {
    /// Used only after find_source has authenticated the exact durable receipt
    /// and full issued-source digest; never from an untrusted candidate record.
    pub fn from_receipt(
        record: Record,
        source: crate::chat::Session,
        proof: HostSessionProof,
        require_exact: bool,
    ) -> Result<Self, String> {
        let (receipt, _) = find_source(&source, &proof, require_exact, Some(&record))?
            .ok_or("The native cleanup receipt is unavailable")?;
        let original_role = registry::OriginalRole::authenticated(&record, &receipt.proof, &proof)?;
        Ok(Self {
            record,
            source,
            proof,
            original_role,
            server_process: None,
            receipt_proof: receipt.proof,
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn close(&self) -> Result<(), String> {
        self.close_with(false, DetachedWork::Stop)
    }

    pub fn close_retaining_receipt(&self) -> Result<(), String> {
        self.close_retaining_receipt_with(DetachedWork::Stop)
    }

    pub fn close_retaining_receipt_with(&self, detached: DetachedWork) -> Result<(), String> {
        self.close_with(true, detached)
    }

    pub(crate) fn close_with(&self, retain: bool, detached: DetachedWork) -> Result<(), String> {
        self.require_cleanup_lease()?;
        if self.receipt(retain, detached)? || self.retire_exited()? {
            return Ok(());
        }
        let (recovery, _) = super::transport::inspect_sources(&self.record, &self.proof, &[])?;
        // A retained source is lineage evidence, not authority over a new
        // daemon owner. Adoption may not silently rotate a successor backwards.
        if recovery.source.proof.as_ref() != Some(&self.proof) {
            return Err("Native cleanup belongs to a different daemon owner".into());
        }
        let mut holder =
            super::transport::adopt_for_close(&self.record, &self.source, &self.proof)?;
        holder.close_inner(retain, detached)
    }

    fn require_cleanup_lease(&self) -> Result<(), String> {
        let paths = crate::daemon::RuntimePaths::discover().map_err(|error| error.to_string())?;
        if crate::daemon::lease_owner(&paths.lock, &self.proof)
            .map_err(|error| error.to_string())?
            != std::process::id()
        {
            return Err("Native cleanup caller no longer owns the daemon lease".into());
        }
        Ok(())
    }

    fn owns_cleanup_record(&self) -> bool {
        let record = &self.record;
        record.kind == Kind::Native
            && record.terminal == self.source.id
            && record.boot == self.proof.boot_id
            && (record.application == crate::instance::APPLICATION_ID
                || self
                    .original_role
                    .as_ref()
                    .is_some_and(|role| role.matches(record, &self.proof)))
    }

    fn retire_discovery(&self) -> Result<(), String> {
        self.require_cleanup_lease()?;
        retire_stopped_discovery(&self.record)
    }

    #[cfg(target_os = "linux")]
    pub(in crate::chat) fn retire_after_transport_loss(&self) -> Result<super::NativeExit, String> {
        use super::NativeExit;

        let Some(server) = self.server_process.as_ref() else {
            return Ok(NativeExit::Unobservable);
        };
        if !self.owns_cleanup_record() {
            return Ok(NativeExit::Unobservable);
        }
        let record = &self.record;
        let exit = crate::chat::runtime::native_holder_exit(&record.holder, &record.root, server)?;
        if matches!(exit, NativeExit::Exited) {
            self.retire_discovery()?;
        }
        Ok(exit)
    }

    /// Retire this authenticated Codex owner after its holder, launcher and
    /// known server have exited. A paired terminal needs its own close proof.
    pub fn retire_exited(&self) -> Result<bool, String> {
        if !self.owns_cleanup_record() {
            return Err("Native cleanup lacks authority over this exact holder".into());
        }
        let record = &self.record;
        if !crate::chat::runtime::codex_owner_abandoned(
            &record.holder,
            &record.root,
            self.server_process.as_ref(),
        )? {
            return Ok(false);
        }
        self.retire_discovery()?;
        Ok(true)
    }

    #[cfg(test)]
    pub fn consume_receipt(&self) -> Result<bool, String> {
        self.receipt(false, DetachedWork::Stop)
    }

    fn matches_receipt(&self, receipt: &Receipt) -> bool {
        receipt.record == self.record
            && receipt.proof == self.receipt_proof
            && (receipt.record.application == crate::instance::APPLICATION_ID
                || self
                    .original_role
                    .as_ref()
                    .is_some_and(|role| role.matches(&receipt.record, &self.proof)))
    }

    /// An update attests only its own scoped release. Ordinary Stop and
    /// Floor Resume have independent whole-tree evidence and scan budgets.
    #[cfg(target_os = "macos")]
    pub(super) fn update_release_receipt(&self) -> Result<bool, String> {
        let digest = source_digest(&self.source)?;
        consume(
            self.record.terminal,
            &self.record.holder,
            ReceiptKind::Update,
            true,
            |receipt| self.matches_receipt(receipt) && receipt.recognizes(digest),
        )
    }

    pub(super) fn receipt(&self, retain: bool, detached: DetachedWork) -> Result<bool, String> {
        #[cfg(target_os = "macos")]
        if detached == DetachedWork::Stop && !supports_scoped_spare(&self.record) {
            // A legacy Darwin close receipt did not encode its cleanup scope.
            return Ok(false);
        }
        let exact = consume(
            self.record.terminal,
            &self.record.holder,
            ReceiptKind::Exact,
            retain,
            |receipt| self.matches_receipt(receipt),
        )?;
        #[cfg(target_os = "linux")]
        let _ = detached;
        #[cfg(target_os = "macos")]
        if !exact && detached == DetachedWork::Spare && supports_scoped_spare(&self.record) {
            return consume(
                self.record.terminal,
                &self.record.holder,
                ReceiptKind::Spared,
                retain,
                |receipt| self.matches_receipt(receipt),
            );
        }
        Ok(exact)
    }
}

/// Before a startup ACK, the parent knows its own exact helper but not yet the
/// provider root PID. Only that helper can attest its descendant cleanup.
#[derive(Clone)]
pub(super) struct Startup {
    pub terminal: TerminalId,
    pub holder: Process,
    pub proof: HostSessionProof,
}

impl Startup {
    pub fn consume(&self) -> Result<bool, String> {
        consume(
            self.terminal,
            &self.holder,
            ReceiptKind::Exact,
            false,
            |receipt| {
                #[cfg(target_os = "macos")]
                if !supports_scoped_spare(&receipt.record) {
                    return false;
                }
                matches!(receipt.record.version, 3 | 4)
                    && receipt.record.terminal == self.terminal
                    && receipt.record.holder == self.holder
                    && receipt.record.kind == Kind::Native
                    && receipt.record.application == crate::instance::APPLICATION_ID
                    && receipt.record.boot == self.proof.boot_id
                    && receipt.proof == self.proof
            },
        )
    }
}

fn consume(
    terminal: TerminalId,
    holder: &Process,
    kind: ReceiptKind,
    retain: bool,
    matches: impl FnOnce(&Receipt) -> bool,
) -> Result<bool, String> {
    let path = path(terminal, holder, kind)?;
    let file = match crate::secure_file::open_existing_private_file(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.to_string()),
    };
    let receipt = read_receipt(file)?;
    if !matches(&receipt) {
        return Err("Native cleanup receipt belongs to another owner".into());
    }
    // Publication precedes discovery retirement. Wait for that final step so
    // acknowledging cleanup also permits immediate same-session replacement.
    if registry::retirement_pending(&receipt.record).map_err(|error| error.to_string())? {
        return Ok(false);
    }
    if retain {
        return Ok(true);
    }
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    Ok(true)
}

fn read_receipt(file: fs::File) -> Result<Receipt, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    file.take(256 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > 256 * 1024 {
        return Err("Native cleanup receipt is oversized".into());
    }
    serde_json::from_slice(&bytes).map_err(|error| error.to_string())
}

/// Read an exact Codex writer's settled receipt for source inspection.
/// This grants no cleanup authority. Cleanup still requires the daemon lease.
#[cfg(target_os = "macos")]
pub fn inspect_closed_source(
    source: &crate::chat::Session,
    boot: &crate::model::BootId,
) -> Result<bool, String> {
    inspect_closed_source_in(source, boot, &registry::directory(Kind::Native)?)
}

#[cfg(target_os = "macos")]
fn inspect_closed_source_in(
    source: &crate::chat::Session,
    boot: &crate::model::BootId,
    directory: &std::path::Path,
) -> Result<bool, String> {
    let Some(issued) = source.proof.as_ref() else {
        return Ok(false);
    };
    if source.launch.provider != crate::agent::Provider::Codex
        || !issued.is_complete()
        || &issued.boot_id != boot
    {
        return Ok(false);
    }
    let control = registry::socket(directory, source.id);
    crate::secure_file::reject_symlink_components(directory).map_err(|error| error.to_string())?;
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.to_string()),
    };
    let has_discovery = || {
        registry::execution_record(&control)
            .map(|record| record.is_some())
            .map_err(|error| error.to_string())
    };
    if has_discovery()? {
        return Ok(false);
    }
    let digest = source_digest(source)?;
    let prefix = format!("{}-", source.id);
    let mut candidates = 0;
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        if !name
            .to_str()
            .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".closed"))
        {
            continue;
        }
        candidates += 1;
        if candidates > 128 {
            return Err("Too many native cleanup receipts for this identity".into());
        }
        let path = entry.path();
        let file = match crate::secure_file::open_existing_private_file_readonly(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.to_string()),
        };
        let receipt = read_receipt(file)?;
        let holder = &receipt.record.holder;
        if matches!(receipt.record.version, 3 | 4)
            && receipt.record.terminal == source.id
            && receipt.record.kind == Kind::Native
            && receipt.record.application == crate::instance::APPLICATION_ID
            && &receipt.record.boot == boot
            && receipt.proof == *issued
            && receipt.paired_closed
            && receipt.recognizes(digest)
            && name == format!("{prefix}{}-{}.closed", holder.pid, holder.start).as_str()
        {
            // The receipt is published before discovery is removed.
            return has_discovery().map(|present| !present);
        }
    }
    Ok(false)
}

/// An exact issued descriptor can retry a completed close after daemon loss.
/// No launch recipe or environment is written into this private receipt.
pub fn closed_source(
    source: &crate::chat::Session,
    proof: &HostSessionProof,
) -> Result<Option<(Record, bool)>, String> {
    Ok(find_source(source, proof, false, None)?
        .map(|(receipt, _)| (receipt.record, receipt.paired_closed)))
}

/// Settles an explicit Stop only with evidence for detached-work cleanup.
pub fn closed_source_for_stop(
    source: &crate::chat::Session,
    proof: &HostSessionProof,
) -> Result<Option<(Record, bool)>, String> {
    Ok(find_source(source, proof, true, None)?
        .map(|(receipt, _)| (receipt.record, receipt.paired_closed)))
}

/// Restricts a retry to the holder captured before the first cleanup attempt.
pub fn closed_source_for_owner(
    source: &crate::chat::Session,
    proof: &HostSessionProof,
    owner: &Record,
    require_exact: bool,
) -> Result<Option<(Record, bool)>, String> {
    Ok(find_source(source, proof, require_exact, Some(owner))?
        .map(|(receipt, _)| (receipt.record, receipt.paired_closed)))
}

/// Retires `record` when it names an owner that has ended: its holder and
/// provider are gone with everything in their process group and session. That
/// is the evidence an abandoned retained actor gives, and discovery deletes
/// such a record. Returns whether it did.
pub fn retire_abandoned(record: &Record) -> Result<bool, String> {
    if record.application != crate::instance::APPLICATION_ID
        || !crate::chat::runtime::retained_actor_abandoned(&record.holder, &record.root)?
    {
        return Ok(false);
    }
    record.remove(&registry::directory(Kind::Native)?);
    Ok(true)
}

fn retire_stopped_discovery(record: &Record) -> Result<(), String> {
    let directory = registry::directory(Kind::Native)?;
    let socket = registry::socket(&directory, record.terminal);
    let owns_record =
        || registry::execution_record(&socket).map(|current| current.as_ref() == Some(record));
    if !owns_record().map_err(|error| error.to_string())? {
        return Ok(());
    }
    // A successor binds before publishing its record. Check the endpoint
    // before unlinking it, and retire the record only after the socket.
    match fs::symlink_metadata(&socket) {
        Ok(entry) => {
            let stopped = registry::with_socket_address(&socket, |address| {
                match crate::agent::observe::socket::connect(address, entry.dev(), entry.ino()) {
                    Ok(_) => Ok(false),
                    Err(error) if error.not_listening => Ok(true),
                    Err(error) => Err(std::io::Error::other(String::from(error))),
                }
            })
            .map_err(|error| error.to_string())?;
            if !stopped {
                return Err(
                    "A native holder still serves this endpoint; discovery was retained".into(),
                );
            }
            if fs::symlink_metadata(&socket)
                .is_ok_and(|current| current.dev() == entry.dev() && current.ino() == entry.ino())
                && owns_record().map_err(|error| error.to_string())?
            {
                match fs::remove_file(&socket) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.to_string()),
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    record
        .remove_record(&directory)
        .map_err(|error| error.to_string())
}

pub fn closed_pair_holder(
    source: &crate::chat::Session,
    proof: &HostSessionProof,
    owner: &Record,
    require_exact: bool,
) -> Result<Option<Record>, String> {
    Ok(find_source(source, proof, require_exact, Some(owner))?
        .and_then(|(receipt, _)| receipt.paired_holder))
}

pub fn confirm_pair_closed(
    source: &crate::chat::Session,
    proof: &HostSessionProof,
    owner: &Record,
    require_exact: bool,
) -> Result<(), String> {
    let (mut receipt, kind) = find_source(source, proof, require_exact, Some(owner))?
        .ok_or("The native cleanup receipt is unavailable")?;
    receipt.paired_closed = true;
    save(
        &path(receipt.record.terminal, &receipt.record.holder, kind)?,
        &receipt,
    )
}

fn find_source(
    source: &crate::chat::Session,
    proof: &HostSessionProof,
    require_exact: bool,
    owner: Option<&Record>,
) -> Result<Option<(Receipt, ReceiptKind)>, String> {
    #[cfg(target_os = "linux")]
    let _ = require_exact;
    let paths = crate::daemon::RuntimePaths::discover().map_err(|error| error.to_string())?;
    if crate::daemon::lease_owner(&paths.lock, proof).map_err(|error| error.to_string())?
        != std::process::id()
    {
        return Err("Native cleanup caller does not own the daemon lease".into());
    }
    let directory = registry::directory(Kind::Native)?;
    let current =
        registry::recovery_candidate(&registry::socket(&directory, source.id), Kind::Native)?;
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let digest = source_digest(source)?;
    let prefix = format!("{}-", source.id);
    let mut candidates = 0;
    #[cfg(target_os = "macos")]
    let mut spared = None;
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        let Some(name) = name.to_str().and_then(|name| name.strip_prefix(&prefix)) else {
            continue;
        };
        let (name, kind) = match name.rsplit_once('.') {
            Some((name, "closed")) => (name, ReceiptKind::Exact),
            #[cfg(target_os = "macos")]
            Some((name, "spared")) => (name, ReceiptKind::Spared),
            _ => continue,
        };
        candidates += 1;
        if candidates > 128 {
            return Err("Too many native cleanup receipts for this identity".into());
        }
        let Some((pid, start)) = name.split_once('-') else {
            continue;
        };
        let (Ok(pid), Ok(start)) = (pid.parse(), start.parse()) else {
            continue;
        };
        let holder = Process { pid, start };
        let mut matched = None;
        let complete = consume(source.id, &holder, kind, true, |receipt| {
            #[cfg(target_os = "macos")]
            if matches!(kind, ReceiptKind::Spared) && !supports_scoped_spare(&receipt.record) {
                return false;
            }
            if matches!(receipt.record.version, 3 | 4)
                && owner.is_none_or(|owner| *owner == receipt.record)
                && receipt.record.terminal == source.id
                && receipt.record.holder == holder
                && receipt.record.kind == Kind::Native
                && (receipt.record.application == crate::instance::APPLICATION_ID
                    || (source.proof.as_ref().is_some_and(|issued| {
                        issued.is_complete() && issued.boot_id == receipt.record.boot
                    }) && registry::OriginalRole::authenticated(
                        &receipt.record,
                        &receipt.proof,
                        proof,
                    )
                    .is_ok()))
                && receipt.record.boot == proof.boot_id
                && receipt.proof.boot_id == proof.boot_id
                && receipt.proof.is_complete()
                && receipt.recognizes(digest)
            {
                matched = Some(receipt.clone());
            }
            // Unrelated old receipts are harmless; only a matching digest is authority.
            true
        })?;
        if complete && let Some(receipt) = matched {
            if current.is_some() {
                return Err("A replacement native holder exists after this exact close receipt; it was not stopped".into());
            }
            #[cfg(target_os = "macos")]
            if matches!(kind, ReceiptKind::Spared) || !supports_scoped_spare(&receipt.record) {
                spared.get_or_insert((receipt, kind));
                continue;
            }
            return Ok(Some((receipt, kind)));
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(receipt) = spared {
        return if require_exact {
            Err("The native close receipt does not prove detached provider cleanup".into())
        } else {
            Ok(Some(receipt))
        };
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn source_inspection_requires_exact_retirement_and_absent_discovery() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let mut source = super::super::tests::recovery().source;
        source.launch.session_id = Some("retired-conversation".into());
        let proof = source.proof.clone().unwrap();
        let boot = &proof.boot_id;
        let record = Record {
            version: 4,
            build: None,
            kind: Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: boot.clone(),
            terminal: source.id,
            holder: Process { pid: 42, start: 1 },
            root: Process { pid: 43, start: 2 },
        };
        let mut receipt = Receipt {
            record,
            proof,
            sources: vec![source_digest(&source).unwrap()],
            archive_head: None,
            paired_closed: true,
            paired_holder: None,
        };
        let boot = receipt.proof.boot_id.clone();
        let path = directory.path().join(format!("{}-42-1.closed", source.id));
        let inspect = |source: &crate::chat::Session| {
            inspect_closed_source_in(source, &boot, directory.path()).unwrap()
        };
        assert!(!inspect(&source));
        save(&path, &receipt).unwrap();
        assert!(inspect(&source));
        let mut different = source.clone();
        different.launch.session_id = Some("different-conversation".into());
        assert!(!inspect(&different));
        different = source.clone();
        different.proof.as_mut().unwrap().host_incarnation = "different-host".into();
        assert!(!inspect(&different));

        receipt.record.create(directory.path()).unwrap();
        assert!(!inspect(&source));
        receipt.record.remove_record(directory.path()).unwrap();
        receipt.paired_closed = false;
        save(&path, &receipt).unwrap();
        assert!(!inspect(&source));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn receiptless_retirement_uses_original_role_and_preserves_same_id_successor() {
        use std::os::unix::process::CommandExt;

        const STAGE: &str = "CAGENTS_NATIVE_RECEIPTLESS_RETIREMENT_TEST";
        let transport_loss = match std::env::var(STAGE).as_deref() {
            Ok("close") => false,
            Ok("transport-loss") => true,
            _ => {
                for stage in ["close", "transport-loss"] {
                    let directory = crate::test_fixture::tempdir().unwrap();
                    let output = std::process::Command::new(std::env::current_exe().unwrap())
                        .args([
                            "--exact",
                            "chat::native_holder::cleanup::tests::receiptless_retirement_uses_original_role_and_preserves_same_id_successor",
                            "--nocapture",
                        ])
                        .env(STAGE, stage)
                        .env("XDG_RUNTIME_DIR", directory.path())
                        .process_group(0)
                        .output()
                        .unwrap();
                    assert!(
                        output.status.success(),
                        "{stage}: {}",
                        String::from_utf8_lossy(&output.stdout)
                    );
                }
                return;
            }
        };

        let current = Process::read(std::process::id() as i32).unwrap();
        assert_eq!(unsafe { libc::getpgrp() }, current.pid);
        let mut source = super::super::tests::recovery().source;
        let issued = source.proof.as_mut().unwrap();
        issued.boot_id = crate::daemon::read_boot_id().unwrap();
        let proof = HostSessionProof {
            host_incarnation: crate::model::HostIncarnation::new("new-package-owner"),
            ..issued.clone()
        };
        let application = match crate::instance::APPLICATION_ID {
            "dev.cagents.Cagents" => "dev.cagents.Cagents.Browserless",
            "dev.cagents.Cagents.Browserless" => "dev.cagents.Cagents",
            development => development,
        };
        let old = Record {
            version: 4,
            build: None,
            kind: Kind::Native,
            application: application.into(),
            boot: proof.boot_id.clone(),
            terminal: source.id,
            holder: if transport_loss {
                Process {
                    pid: i32::MAX,
                    start: 1,
                }
            } else {
                Process {
                    pid: current.pid,
                    start: current.start - 1,
                }
            },
            root: Process {
                pid: i32::MAX - 1,
                start: 1,
            },
        };
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        // Recreate the capability retained after adoption, with no live
        // original to inspect and no receipt to read.
        let original_role = registry::OriginalRole::authenticated(&old, issued, &proof).unwrap();
        assert_eq!(original_role.is_some(), !crate::instance::IS_DEVELOPMENT);

        let directory = registry::directory(Kind::Native).unwrap();
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        let socket = registry::socket(&directory, source.id);
        drop(registry::bind(&socket).unwrap());
        old.create(&directory).unwrap();

        let mut owner = Detached {
            record: old.clone(),
            source,
            proof: proof.clone(),
            original_role: None,
            server_process: transport_loss.then(|| old.root.clone()),
            receipt_proof: proof,
        };
        let retire = |owner: &Detached| {
            if transport_loss {
                owner
                    .retire_after_transport_loss()
                    .map(|exit| matches!(exit, super::super::NativeExit::Exited))
            } else {
                owner.retire_exited()
            }
        };
        if !transport_loss || original_role.is_some() {
            assert!(!retire_abandoned(&old).unwrap());
        }
        if original_role.is_some() {
            assert!(!matches!(retire(&owner), Ok(true)));
            assert_eq!(
                registry::execution_record(&socket).unwrap(),
                Some(old.clone())
            );
            assert!(socket.exists());
        }
        owner.original_role = original_role;
        fs::remove_file(&socket).unwrap();
        let starting = registry::bind(&socket).unwrap();
        assert!(
            retire(&owner).is_err(),
            "a successor can bind before publishing"
        );
        assert_eq!(
            registry::execution_record(&socket).unwrap(),
            Some(old.clone())
        );
        assert!(socket.exists());
        drop(starting);

        assert!(retire(&owner).unwrap());
        assert!(registry::execution_record(&socket).unwrap().is_none());
        assert!(!socket.exists());

        let listener = registry::bind(&socket).unwrap();
        let successor = Record {
            application: crate::instance::APPLICATION_ID.into(),
            holder: current.clone(),
            root: current,
            ..old
        };
        successor.create(&directory).unwrap();
        assert!(retire(&owner).unwrap());
        assert_eq!(
            registry::execution_record(&socket).unwrap(),
            Some(successor)
        );
        let _peer = registry::connect(&socket).unwrap();
        listener.accept().unwrap();
    }

    #[test]
    fn detached_receipt_keeps_publishing_proof_separate_from_successor_authority() {
        // Pure receipt matcher: actual construction still requires find_source's
        // exact digest, current lease, dead owner and discovery-retirement checks.
        let source = super::super::tests::recovery().source;
        let original = source.proof.clone().unwrap();
        let mut successor = original.clone();
        successor.host_incarnation = "successor-cleanup".into();
        let record = Record {
            version: 4,
            build: None,
            kind: Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: original.boot_id.clone(),
            terminal: source.id,
            holder: Process { pid: 42, start: 1 },
            root: Process { pid: 43, start: 2 },
        };
        let receipt = Receipt {
            record: record.clone(),
            proof: original.clone(),
            sources: vec![source_digest(&source).unwrap()],
            archive_head: None,
            paired_closed: true,
            paired_holder: None,
        };
        let detached = Detached {
            record,
            source,
            proof: successor.clone(),
            original_role: None,
            server_process: None,
            receipt_proof: original,
        };
        assert_ne!(detached.proof, detached.receipt_proof);
        assert!(detached.matches_receipt(&receipt));
        let mut changed = receipt.clone();
        changed.proof = successor;
        assert!(!detached.matches_receipt(&changed));
        changed = receipt.clone();
        changed.record.holder.start += 1;
        assert!(!detached.matches_receipt(&changed));
        changed = receipt;
        changed.record.application = "another.installation".into();
        assert!(!detached.matches_receipt(&changed));
    }
}
