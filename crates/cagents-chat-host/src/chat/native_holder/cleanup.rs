//! Exact cleanup evidence outlives a lost Release acknowledgment. It contains
//! process/lease identities and, for a timed idle release, hashed launch
//! settings and the provider's startup policy.

use std::{
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

use serde::{Deserialize, Serialize};

use crate::{
    daemon::{
        holder_registry::{self as registry, Kind, Process, Record},
        owned_children::DetachedWork,
    },
    model::{BootId, HostSessionProof, TerminalId},
};

mod legacy;
mod store;

use super::CodexParkedProof;
use legacy::Legacy;
use store::Store;

const MAX_RECEIPT_BYTES: usize = 256 * 1024;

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

#[derive(Clone, Copy, PartialEq, Eq)]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codex_parked: Option<CodexParkedProof>,
}

impl Receipt {
    fn names(&self, terminal: TerminalId, holder: &Process) -> bool {
        matches!(self.record.version, 3 | 4)
            && self.record.terminal == terminal
            && self.record.holder == *holder
            && self.record.kind == Kind::Native
            && self.record.boot == self.proof.boot_id
            && self.proof.is_complete()
    }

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

    fn parked_for(&self, source: &crate::chat::Session) -> Option<&CodexParkedProof> {
        self.codex_parked.as_ref().filter(|parked| {
            self.paired_closed
                && self.paired_holder.is_none()
                && parked.names_thread(source.launch.session_id.as_deref())
        })
    }
}

pub(super) fn source_digest(source: &crate::chat::Session) -> Result<[u8; 32], String> {
    use sha2::{Digest, Sha256};
    Ok(Sha256::digest(serde_json::to_vec(source).map_err(|error| error.to_string())?).into())
}

impl ReceiptKind {
    const ORDINARY: &'static [Self] = &[
        Self::Exact,
        #[cfg(target_os = "macos")]
        Self::Spared,
    ];

    fn extension(self) -> &'static str {
        match self {
            Self::Exact => "closed",
            #[cfg(target_os = "macos")]
            Self::Spared => "spared",
            #[cfg(target_os = "macos")]
            Self::Update => "update-release",
        }
    }

    fn ordinary(extension: &str) -> Option<Self> {
        match extension {
            "closed" => Some(Self::Exact),
            #[cfg(target_os = "macos")]
            "spared" => Some(Self::Spared),
            _ => None,
        }
    }

    fn is_ordinary(self) -> bool {
        Self::ordinary(self.extension()).is_some()
    }
}

pub(super) fn publish(
    record: &Record,
    proof: &HostSessionProof,
    recovery: &super::Recovery,
    kind: ReceiptKind,
    indexed_receipts: bool,
    codex_parked: Option<&CodexParkedProof>,
    busy_timeout: Option<std::time::Duration>,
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
        codex_parked: codex_parked.cloned(),
    };
    let directory = registry::directory(Kind::Native)?;
    if indexed_receipts && kind.is_ordinary() {
        let mut store = match busy_timeout {
            Some(timeout) => Store::writer_with_busy_timeout(&directory, timeout)?,
            None => Store::writer(&directory)?,
        };
        if store.publish(&receipt, kind)? {
            return Ok(());
        }
    }
    save(
        &legacy::path(&directory, record.terminal, &record.holder, kind),
        &receipt,
    )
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
        codex_parked: None,
    };
    Store::writer(&registry::directory(Kind::Native)?)?.insert([(receipt, ReceiptKind::Exact)])
}

fn save(path: &Path, receipt: &Receipt) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or("Native cleanup receipt has no directory")?;
    let payload = serde_json::to_vec(receipt).map_err(|error| error.to_string())?;
    if payload.len() > MAX_RECEIPT_BYTES {
        return Err("Native cleanup receipt is oversized".into());
    }
    let temporary = parent.join(format!(".cleanup-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&temporary)
            .map_err(|error| error.to_string())?;
        file.write_all(&payload)
            .map_err(|error| error.to_string())?;
        file.flush().map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
        fs::rename(&temporary, path).map_err(|error| error.to_string())?;
        fs::File::open(parent)
            .and_then(|file| file.sync_all())
            .map_err(|error| error.to_string())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    } else {
        Legacy::invalidate(parent);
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

    /// How the server ended, once it has: for a log or the registry, and for
    /// the chat, which also gets what it printed last.
    #[cfg(target_os = "linux")]
    pub(in crate::chat) fn exit_reports(&self) -> (String, String) {
        let server = self.server_process.as_ref();
        (
            super::exit_status_report(&self.record, server),
            super::exit_report(&self.record, server),
        )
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
            &self.record.boot,
            self.record.terminal,
            &self.record.holder,
            ReceiptKind::Update,
            true,
            Some(&self.proof),
            |receipt| self.matches_receipt(receipt) && receipt.recognizes(digest),
        )
    }

    pub(super) fn receipt(&self, retain: bool, detached: DetachedWork) -> Result<bool, String> {
        self.release_receipt(retain, detached, None)
    }

    pub(super) fn release_receipt(
        &self,
        retain: bool,
        detached: DetachedWork,
        parked: Option<&CodexParkedProof>,
    ) -> Result<bool, String> {
        #[cfg(target_os = "macos")]
        if detached == DetachedWork::Stop && !supports_scoped_spare(&self.record) {
            // A legacy Darwin close receipt did not encode its cleanup scope.
            return Ok(false);
        }
        let exact = consume(
            &self.record.boot,
            self.record.terminal,
            &self.record.holder,
            ReceiptKind::Exact,
            retain,
            Some(&self.proof),
            |receipt| {
                self.matches_receipt(receipt)
                    && parked.is_none_or(|proof| receipt.codex_parked.as_ref() == Some(proof))
            },
        )?;
        #[cfg(target_os = "linux")]
        let _ = detached;
        #[cfg(target_os = "macos")]
        if !exact && detached == DetachedWork::Spare && supports_scoped_spare(&self.record) {
            return consume(
                &self.record.boot,
                self.record.terminal,
                &self.record.holder,
                ReceiptKind::Spared,
                retain,
                Some(&self.proof),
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
            &self.proof.boot_id,
            self.terminal,
            &self.holder,
            ReceiptKind::Exact,
            false,
            Some(&self.proof),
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
    boot: &BootId,
    terminal: TerminalId,
    holder: &Process,
    kind: ReceiptKind,
    retain: bool,
    retire_dead: Option<&HostSessionProof>,
    matches: impl FnOnce(&Receipt) -> bool,
) -> Result<bool, String> {
    let directory = registry::directory(Kind::Native)?;
    let path = legacy::path(&directory, terminal, holder, kind);
    let indexed = if kind.is_ordinary() {
        Store::open(&directory, false)?
            .map(|store| store.owner(boot, terminal, holder, kind))
            .transpose()?
            .flatten()
    } else {
        None
    };
    let in_store = indexed.is_some();
    let receipt = match indexed {
        Some(receipt) => receipt,
        None => match legacy::read(&path)? {
            Some(receipt) => receipt,
            None => return Ok(false),
        },
    };
    if !matches(&receipt) {
        return Err("Native cleanup receipt belongs to another owner".into());
    }
    // Publication precedes discovery retirement. Wait for that final step so
    // acknowledging cleanup also permits immediate same-session replacement.
    // If the authenticated holder died after publishing and before retiring
    // discovery (including a cross-role holder verified by `matches`), safely
    // retire its stopped discovery while this caller holds the daemon lease.
    if registry::retirement_pending_in(&directory, &receipt.record)
        .map_err(|error| error.to_string())?
    {
        let retired = retire_dead
            .filter(|proof| require_lease(proof).is_ok())
            .map(|_| {
                receipt
                    .record
                    .retire_dead_discovery(&directory)
                    .map_err(|error| error.to_string())
            })
            .transpose()?
            .unwrap_or(false);
        if !retired {
            return Ok(false);
        }
    }
    if retain {
        if !in_store && kind.is_ordinary() {
            Store::writer(&directory)?.insert([(receipt, kind)])?;
            legacy::remove(&path)?;
        }
    } else {
        legacy::remove(&path)?;
        if in_store {
            Store::writer(&directory)?.remove(&receipt.record, kind)?;
        }
    }
    Ok(true)
}

fn read_receipt(file: fs::File) -> Result<Receipt, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    file.take(MAX_RECEIPT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > MAX_RECEIPT_BYTES {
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
    let has_discovery = || {
        registry::execution_record(&control)
            .map(|record| record.is_some())
            .map_err(|error| error.to_string())
    };
    if has_discovery()? {
        return Ok(false);
    }
    let matched = visit_source_with(
        &SourceQuery {
            directory,
            source,
            boot,
            owner: None,
            kinds: &[ReceiptKind::Exact],
            retire_dead: false,
        },
        |receipt| {
            receipt.record.application == crate::instance::APPLICATION_ID
                && receipt.proof == *issued
                && receipt.paired_closed
        },
        |_, _| true,
    )?;
    Ok(matched.is_some() && !has_discovery()?)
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

/// Read a same-boot idle proof for the exact issued, unpaired Codex source.
/// This follows the original close receipt's authority and discovery checks.
pub fn parked_codex_source(
    source: &crate::chat::Session,
    proof: &HostSessionProof,
) -> Result<Option<CodexParkedProof>, String> {
    if !source.owns_codex_listener()
        || source.terminal.is_some()
        || !source.has_valid_native_continuity()
        || source
            .proof
            .as_ref()
            .is_none_or(|issued| !issued.is_complete() || issued.boot_id != proof.boot_id)
        || source.launch.session_id.is_none()
    {
        return Ok(None);
    }
    require_lease(proof)?;
    let directory = registry::directory(Kind::Native)?;
    let parked = newest_source_receipt(&directory, source, proof, true)?
        .and_then(|receipt| receipt.parked_for(source).cloned());
    if parked.is_some() {
        require_no_replacement(&directory, source.id)?;
    }
    Ok(parked)
}

/// Once an exact same-boot replacement publishes, its predecessor's idle
/// proof stops describing the current conversation. The cleanup proof remains.
pub fn supersede_parked_codex_source(
    source: &crate::chat::Session,
    proof: &HostSessionProof,
) -> Result<(), String> {
    let issued = source
        .proof
        .as_ref()
        .filter(|issued| issued.is_complete() && issued.boot_id == proof.boot_id)
        .filter(|_| source.owns_codex_listener() && source.terminal.is_none())
        .ok_or("A parked Codex source must belong to this boot to be superseded")?;
    require_lease(proof)?;
    let directory = registry::directory(Kind::Native)?;
    let Some(store) = Store::open(&directory, false)? else {
        return Ok(());
    };
    let digest = source_digest(source)?;
    for (receipt, kind) in store.source(&issued.boot_id, source.id, digest)? {
        if receipt.proof == *issued
            && receipt.codex_parked.is_some()
            && authenticated_source_receipt(source, proof, &receipt)
        {
            Store::writer(&directory)?.clear_codex_park(&receipt.record, issued, kind)?;
        }
    }
    Ok(())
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
    let (receipt, kind) = find_source(source, proof, require_exact, Some(owner))?
        .ok_or("The native cleanup receipt is unavailable")?;
    if receipt.paired_closed {
        return Ok(());
    }
    let directory = registry::directory(Kind::Native)?;
    let mut store = Store::writer(&directory)?;
    store.insert([(receipt, kind)])?;
    store.confirm_pair(owner, kind)?;
    legacy::remove(&legacy::path(
        &directory,
        owner.terminal,
        &owner.holder,
        kind,
    ))
}

/// Import the previous holder format before servicing requests. Receipts from
/// this boot remain available even after a successor starts, since a saved
/// pane can still reference the predecessor.
pub fn maintain_close_receipts(proof: &HostSessionProof) -> Result<(), String> {
    require_lease(proof)?;
    let directory = registry::directory(Kind::Native)?;
    Legacy::compact(&directory, &proof.boot_id)?;
    if directory
        .join(store::FILE_NAME)
        .try_exists()
        .map_err(|error| error.to_string())?
    {
        let store = Store::writer(&directory)?;
        store.forget_prior_boots(&proof.boot_id)?;
        store.use_flat_publication(false)?;
    }
    Ok(())
}

#[cfg(feature = "test-support")]
pub fn fixture_initialize_close_receipts() -> Result<(), String> {
    Store::writer(&registry::directory(Kind::Native)?).map(drop)
}

/// The stopped-store maintenance operation restores receipts in the format
/// understood by the preceding daemon before it can be selected again.
pub fn export_close_receipts_for_downgrade() -> Result<(), String> {
    let directory = registry::directory(Kind::Native)?;
    let boot = crate::daemon::read_boot_id().map_err(|error| error.to_string())?;
    export_close_receipts(&directory, &boot)
}

fn export_close_receipts(directory: &Path, boot: &BootId) -> Result<(), String> {
    if !directory.try_exists().map_err(|error| error.to_string())? {
        return Ok(());
    }
    let store = Store::writer(directory)?;
    // A holder can exit even with the daemon stopped. Subsequent releases
    // must publish flat proof so the preceding daemon can discover them.
    store.use_flat_publication(true)?;
    let export = (|| {
        let mut counts = legacy::flat_counts(directory)?;
        store.visit_boot(boot, |mut receipt, kind| {
            let record = &receipt.record;
            let path = legacy::path(directory, record.terminal, &record.holder, kind);
            let count = counts.entry(record.terminal).or_default();
            if let Some(existing) = legacy::read(&path)? {
                if receipt.record != existing.record
                    || receipt.proof != existing.proof
                    || receipt.paired_holder != existing.paired_holder
                    || receipt.archive_head != existing.archive_head
                {
                    return Err(
                        "Cannot replace a different flat native close receipt during downgrade"
                            .into(),
                    );
                }
                receipt.paired_closed |= existing.paired_closed;
                // An interrupted export can leave additional indexed digests
                // inline in its flat copy.
                for digest in &existing.sources {
                    if !receipt.sources.contains(digest) {
                        receipt.sources.push(*digest);
                    }
                }
                if *count <= 128 && receipt == existing {
                    return Ok(());
                }
            } else {
                *count += 1;
            }
            if *count > 128 {
                return Err(
                    "The previous daemon cannot read all exact native close receipts for this pane"
                        .into(),
                );
            }
            save(&path, &receipt)
        })?;
        // Once every flat file is durable, the old daemon owns the receipts.
        // Its later consumption must not resurrect a stale copy on re-upgrade.
        store.finish_export(boot)
    })();
    Legacy::invalidate(directory);
    if export.is_err()
        && let Err(error) = store.use_flat_publication(false)
    {
        tracing::warn!(%error, "could not restore indexed native receipt publication after export failure");
    }
    export
}

fn require_lease(proof: &HostSessionProof) -> Result<(), String> {
    let paths = crate::daemon::RuntimePaths::discover().map_err(|error| error.to_string())?;
    if crate::daemon::lease_owner(&paths.lock, proof).map_err(|error| error.to_string())?
        != std::process::id()
    {
        return Err("Native cleanup caller does not own the daemon lease".into());
    }
    Ok(())
}

fn authenticated_source_receipt(
    source: &crate::chat::Session,
    proof: &HostSessionProof,
    receipt: &Receipt,
) -> bool {
    receipt.record.application == crate::instance::APPLICATION_ID
        || (source
            .proof
            .as_ref()
            .is_some_and(|issued| issued.is_complete() && issued.boot_id == receipt.record.boot)
            && registry::OriginalRole::authenticated(&receipt.record, &receipt.proof, proof)
                .is_ok())
}

fn require_no_replacement(directory: &Path, source: TerminalId) -> Result<(), String> {
    let control = registry::socket(directory, source);
    if registry::recovery_candidate(&control, Kind::Native)?.is_some() {
        return Err(
            "A replacement native holder exists after this exact close receipt; it was not stopped"
                .into(),
        );
    }
    Ok(())
}

struct SourceQuery<'a> {
    directory: &'a Path,
    source: &'a crate::chat::Session,
    boot: &'a BootId,
    owner: Option<&'a Record>,
    kinds: &'a [ReceiptKind],
    retire_dead: bool,
}

fn newest_source_receipt(
    directory: &Path,
    source: &crate::chat::Session,
    proof: &HostSessionProof,
    retire_dead: bool,
) -> Result<Option<Receipt>, String> {
    let mut newest: Option<Receipt> = None;
    let mut ambiguous = false;
    visit_source_with(
        &SourceQuery {
            directory,
            source,
            boot: &proof.boot_id,
            owner: None,
            kinds: ReceiptKind::ORDINARY,
            retire_dead,
        },
        |receipt| authenticated_source_receipt(source, proof, receipt),
        |receipt, _| {
            match newest.as_ref().map(|previous| {
                receipt
                    .record
                    .holder
                    .start
                    .cmp(&previous.record.holder.start)
            }) {
                None | Some(std::cmp::Ordering::Greater) => {
                    newest = Some(receipt.clone());
                    ambiguous = false;
                }
                Some(std::cmp::Ordering::Equal) => {
                    ambiguous |= newest.as_ref().is_some_and(|previous| {
                        previous.record != receipt.record
                            || previous.proof != receipt.proof
                            || previous.codex_parked != receipt.codex_parked
                    });
                }
                Some(std::cmp::Ordering::Less) => {}
            }
            // An ordinary receipt from a newer exact holder supersedes an older
            // timed one. Visit every matching issuer before inspecting its proof.
            false
        },
    )?;
    Ok(newest.filter(|_| !ambiguous))
}

fn find_source(
    source: &crate::chat::Session,
    proof: &HostSessionProof,
    require_exact: bool,
    owner: Option<&Record>,
) -> Result<Option<(Receipt, ReceiptKind)>, String> {
    #[cfg(target_os = "linux")]
    let _ = require_exact;
    require_lease(proof)?;
    let directory = registry::directory(Kind::Native)?;
    #[cfg(target_os = "macos")]
    let mut spared = None;
    let exact = visit_source_with(
        &SourceQuery {
            directory: &directory,
            source,
            boot: &proof.boot_id,
            owner,
            kinds: ReceiptKind::ORDINARY,
            retire_dead: true,
        },
        |receipt| authenticated_source_receipt(source, proof, receipt),
        |receipt, kind| {
            #[cfg(target_os = "macos")]
            if kind == ReceiptKind::Spared || !supports_scoped_spare(&receipt.record) {
                if kind == ReceiptKind::Exact || supports_scoped_spare(&receipt.record) {
                    spared.get_or_insert_with(|| (receipt.clone(), kind));
                }
                return false;
            }
            #[cfg(target_os = "linux")]
            let _ = (receipt, kind);
            true
        },
    )?;
    #[cfg(target_os = "macos")]
    let matched = exact.or(spared);
    #[cfg(target_os = "linux")]
    let matched = exact;
    if let Some((receipt, kind)) = &matched {
        require_no_replacement(&directory, source.id)?;
        #[cfg(target_os = "macos")]
        if require_exact
            && (*kind == ReceiptKind::Spared || !supports_scoped_spare(&receipt.record))
        {
            return Err("The native close receipt does not prove detached provider cleanup".into());
        }
        #[cfg(target_os = "linux")]
        let _ = (receipt, kind);
    }
    Ok(matched)
}

#[cfg(test)]
fn visit_source(
    directory: &Path,
    source: &crate::chat::Session,
    boot: &BootId,
    owner: Option<&Record>,
    kinds: &[ReceiptKind],
    accepts: impl FnMut(&Receipt, ReceiptKind) -> bool,
) -> Result<Option<(Receipt, ReceiptKind)>, String> {
    visit_source_with(
        &SourceQuery {
            directory,
            source,
            boot,
            owner,
            kinds,
            retire_dead: false,
        },
        |_| true,
        accepts,
    )
}

fn visit_source_with(
    query: &SourceQuery<'_>,
    mut authorized: impl FnMut(&Receipt) -> bool,
    mut accepts: impl FnMut(&Receipt, ReceiptKind) -> bool,
) -> Result<Option<(Receipt, ReceiptKind)>, String> {
    let directory = query.directory;
    let source = query.source;
    let boot = query.boot;
    let owner = query.owner;
    let kinds = query.kinds;
    let digest = source_digest(source)?;
    let mut admits = |receipt: &Receipt, kind| -> Result<bool, String> {
        if !kinds.contains(&kind)
            || !receipt.names(source.id, &receipt.record.holder)
            || &receipt.record.boot != boot
            || !owner.is_none_or(|owner| *owner == receipt.record)
            || !authorized(receipt)
        {
            return Ok(false);
        }
        if registry::retirement_pending_in(directory, &receipt.record)
            .map_err(|error| error.to_string())?
            && (!query.retire_dead
                || !receipt
                    .record
                    .retire_dead_discovery(directory)
                    .map_err(|error| error.to_string())?)
        {
            return Ok(false);
        }
        Ok(accepts(receipt, kind))
    };
    let read_index = || match Store::open(directory, false)? {
        Some(store) => store.source(boot, source.id, digest),
        None => Ok(Vec::new()),
    };
    for (receipt, kind) in read_index()? {
        if admits(&receipt, kind)? {
            return Ok(Some((receipt, kind)));
        }
    }
    let (owners, mut check_import, rescan_flat): (Vec<_>, _, _) = match owner {
        Some(owner) => (vec![owner.holder.clone()], false, false),
        None => {
            let (legacy, cold) = Legacy::for_directory(directory)?;
            (legacy.owners(source.id).collect(), cold, !cold)
        }
    };
    for holder in &owners {
        for &kind in kinds {
            let path = legacy::path(directory, source.id, holder, kind);
            let Some(receipt) = legacy::read(&path)? else {
                check_import = true;
                continue;
            };
            if receipt.record.holder == *holder
                && receipt.recognizes(digest)
                && admits(&receipt, kind)?
            {
                return Ok(Some((receipt, kind)));
            }
        }
    }
    if rescan_flat {
        // A flat receipt may have been exported or published after the cached
        // scan (even within the same filesystem timestamp tick).
        let fresh_owners = Legacy::scan_terminal_files(directory, source.id)?;
        let mut discovered_new = false;
        for holder in fresh_owners {
            if owners.contains(&holder) {
                continue;
            }
            discovered_new = true;
            for &kind in kinds {
                let path = legacy::path(directory, source.id, &holder, kind);
                let Some(receipt) = legacy::read(&path)? else {
                    check_import = true;
                    continue;
                };
                if receipt.record.holder == holder
                    && receipt.recognizes(digest)
                    && admits(&receipt, kind)?
                {
                    Legacy::invalidate(directory);
                    return Ok(Some((receipt, kind)));
                }
            }
        }
        if discovered_new {
            Legacy::invalidate(directory);
        }
        check_import = true;
    }
    // A read-only inspector can run while the serving daemon imports a
    // flat receipt. If the file vanished, check the committed replacement.
    if check_import {
        for (receipt, kind) in read_index()? {
            if admits(&receipt, kind)? {
                return Ok(Some((receipt, kind)));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt_for(source: &crate::chat::Session, pid: i32) -> Receipt {
        let proof = source.proof.clone().unwrap();
        Receipt {
            record: Record {
                version: 4,
                build: None,
                kind: Kind::Native,
                application: crate::instance::APPLICATION_ID.into(),
                boot: proof.boot_id.clone(),
                terminal: source.id,
                holder: Process { pid, start: 1 },
                root: Process {
                    pid: pid + 1,
                    start: 2,
                },
            },
            proof,
            sources: vec![source_digest(source).unwrap()],
            archive_head: None,
            paired_closed: false,
            paired_holder: None,
            codex_parked: None,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn timed_codex_settings_attach_only_to_the_exact_receipt() {
        use super::super::CodexParkedLaunch;
        use crate::{account::scope::LaunchAccountScope, agent::Provider};

        let directory = crate::test_fixture::tempdir().unwrap();
        let directory = directory.path();
        let mut source = super::super::tests::recovery().source;
        source.launch.session_id = Some("confirmed-thread".into());
        let mut receipt = receipt_for(&source, i32::MAX - 1);
        receipt.paired_closed = true;
        let boot = &receipt.proof.boot_id;
        let mut store = Store::writer(directory).unwrap();
        store
            .insert([(receipt.clone(), ReceiptKind::Exact)])
            .unwrap();
        let read = |source: &crate::chat::Session, proof: &HostSessionProof| {
            newest_source_receipt(directory, source, proof, false)
                .unwrap()
                .filter(|receipt| receipt.parked_for(source).is_some())
        };
        assert!(read(&source, &receipt.proof).is_none());
        let account = LaunchAccountScope {
            provider: Provider::Codex,
            canonical_home: directory.into(),
            device: 1,
            inode: 2,
            registered_id: None,
            purge_ids: vec![],
        };
        let parked = CodexParkedLaunch::capture(
            &account,
            &[("OPENAI_API_KEY".into(), "fixture-secret-value".into())]
                .into_iter()
                .collect(),
        )
        .park(
            "confirmed-thread".into(),
            Some("fixture-model".into()),
            Some("medium".into()),
            serde_json::from_value(serde_json::json!({
                "approval": "on-request",
                "sandbox": {"type": "workspaceWrite"},
                "service_tier": "flex"
            }))
            .unwrap(),
        );
        let mut timed = receipt.clone();
        timed.codex_parked = Some(parked);
        assert!(store.publish(&timed, ReceiptKind::Exact).unwrap());
        let read_receipt = read(&source, &receipt.proof).unwrap();
        let payload = serde_json::to_string(&read_receipt).unwrap();
        assert!(!payload.contains("fixture-secret-value"));
        assert_eq!(
            read_receipt.parked_for(&source).unwrap().model_settings(),
            (Some("fixture-model"), Some("medium"))
        );
        let mut other_source = source.clone();
        other_source.launch.session_id = Some("other-thread".into());
        assert!(read(&other_source, &receipt.proof).is_none());
        let mut other_boot = receipt.proof.clone();
        other_boot.boot_id = BootId::new("other-boot");
        assert!(read(&source, &other_boot).is_none());
        let mut ordinary = receipt.clone();
        ordinary.record.holder.pid -= 2;
        // When the boot clock ties across two distinct holders, the exact
        // source alone cannot say which released last.
        store
            .insert([(ordinary.clone(), ReceiptKind::Exact)])
            .unwrap();
        assert!(read(&source, &receipt.proof).is_none());
        store.remove(&ordinary.record, ReceiptKind::Exact).unwrap();
        ordinary.record.holder.start += 1;
        store
            .insert([(ordinary.clone(), ReceiptKind::Exact)])
            .unwrap();
        assert!(read(&source, &receipt.proof).is_none());
        store.remove(&ordinary.record, ReceiptKind::Exact).unwrap();
        let mut newer = receipt.proof.clone();
        newer.host_incarnation = "new-daemon".into();
        store
            .clear_codex_park(&receipt.record, &newer, ReceiptKind::Exact)
            .unwrap();
        assert!(read(&source, &receipt.proof).is_some());
        store
            .clear_codex_park(&receipt.record, &receipt.proof, ReceiptKind::Exact)
            .unwrap();
        assert!(read(&source, &receipt.proof).is_none());
        let exact = store
            .owner(boot, source.id, &receipt.record.holder, ReceiptKind::Exact)
            .unwrap()
            .unwrap();
        assert!(exact == receipt);
    }

    #[test]
    fn compaction_preserves_exact_predecessor_and_late_legacy_release() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let directory = directory.path();
        let original = super::super::tests::recovery().source;
        let boot = &original.proof.as_ref().unwrap().boot_id;
        let mut original_receipt = receipt_for(&original, 100);
        let pair = Record {
            kind: Kind::Terminal,
            terminal: TerminalId::new(),
            holder: Process {
                pid: 701,
                start: 123,
            },
            ..original_receipt.record.clone()
        };
        original_receipt.paired_holder = Some(pair.clone());
        let holder = &original_receipt.record.holder;
        let flat = legacy::path(directory, original.id, holder, ReceiptKind::Exact);
        save(&flat, &original_receipt).unwrap();

        // Other incarnations of the same pane cannot spend the exact lookup's
        // budget. A successor has its own descriptor while the pane can still
        // retry from the original issuance.
        for turn in 1..=130 {
            let mut switched = original.clone();
            switched.launch.session_id = Some(format!("switched-{turn}"));
            let receipt = receipt_for(&switched, 100 + turn);
            let path = legacy::path(
                directory,
                original.id,
                &receipt.record.holder,
                ReceiptKind::Exact,
            );
            save(&path, &receipt).unwrap();
        }
        let successor = super::super::tests::recovery().source;
        let successor_receipt = receipt_for(&successor, 300);
        successor_receipt.record.create(directory).unwrap();

        Legacy::compact(directory, boot).unwrap();
        assert!(!flat.exists());
        assert!(
            Legacy::for_directory(directory)
                .unwrap()
                .0
                .owners(original.id)
                .next()
                .is_none()
        );
        let get = |source: &crate::chat::Session| {
            visit_source(
                directory,
                source,
                boot,
                None,
                ReceiptKind::ORDINARY,
                |_, _| true,
            )
            .unwrap()
        };
        assert!(get(&successor).is_none());
        let (matched, kind) = get(&original).unwrap();
        assert_eq!(matched.record, original_receipt.record);
        assert_eq!(matched.paired_holder.as_ref(), Some(&pair));
        assert!(!matched.paired_closed);

        // A reader with the old scan limit cannot take custody of this
        // pane's receipts. Keep all indexed proof if export is refused.
        assert!(export_close_receipts(directory, boot).is_err());
        assert!(get(&original).is_some());

        // An interrupted export and re-import cannot undo proof from the
        // matching paired owner, whichever format confirmed it first.
        let mut confirmed = original_receipt.clone();
        confirmed.paired_closed = true;
        save(&flat, &confirmed).unwrap();
        Legacy::compact(directory, boot).unwrap();
        assert!(get(&original).unwrap().0.paired_closed);
        assert!(kind == ReceiptKind::Exact);
        save(&flat, &original_receipt).unwrap();
        Legacy::compact(directory, boot).unwrap();
        assert!(get(&original).unwrap().0.paired_closed);
        assert!(!flat.exists());

        let late = legacy::path(
            directory,
            successor.id,
            &successor_receipt.record.holder,
            ReceiptKind::Exact,
        );
        save(&late, &successor_receipt).unwrap();
        assert!(
            get(&successor).is_none(),
            "publication alone does not retire discovery"
        );
        successor_receipt.record.remove_record(directory).unwrap();
        assert_eq!(get(&successor).unwrap().0.record, successor_receipt.record);
        let mut unissued = original.clone();
        unissued.launch.session_id = Some("never-issued".into());
        assert!(get(&unissued).is_none());
    }

    #[test]
    fn archive_alias_remains_searchable_after_its_lineage_is_reclaimed() {
        const FIXTURE: &str = "CAGENTS_NATIVE_RECEIPT_ARCHIVE_TEST";
        let Some(fixture) = std::env::var_os(FIXTURE) else {
            let directory = crate::test_fixture::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "chat::native_holder::cleanup::tests::archive_alias_remains_searchable_after_its_lineage_is_reclaimed"])
                .env(FIXTURE, directory.path())
                .env("XDG_DATA_HOME", directory.path().join("data"))
                .env("HOME", directory.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        };
        let fixture = Path::new(&fixture);
        let directory = fixture.join("receipts");
        let earlier = super::super::tests::recovery().source;
        let mut current = earlier.clone();
        current.launch.session_id = Some("confirmed-thread".into());
        let mut receipt = receipt_for(&current, 42);
        let archive = crate::upgrade::handoff::Store::discover().unwrap();
        receipt.archive_head = Some(archive.append_native_source(None, &earlier).unwrap());
        let archive_directory = archive.path.parent().unwrap().canonicalize().unwrap();
        assert!(archive_directory.starts_with(fixture.canonicalize().unwrap()));
        drop(archive);
        Store::writer(&directory)
            .unwrap()
            .insert([(receipt.clone(), ReceiptKind::Exact)])
            .unwrap();
        fs::rename(archive_directory, fixture.join("retired-archive")).unwrap();
        let result = visit_source(
            &directory,
            &earlier,
            &receipt.record.boot,
            None,
            ReceiptKind::ORDINARY,
            |_, _| true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.0.record, receipt.record);
        export_close_receipts(&directory, &receipt.record.boot).unwrap();
        let mut store = Store::writer(&directory).unwrap();
        assert!(
            store
                .owner(
                    &receipt.record.boot,
                    earlier.id,
                    &receipt.record.holder,
                    ReceiptKind::Exact
                )
                .unwrap()
                .is_none()
        );
        assert!(!store.publish(&receipt, ReceiptKind::Exact).unwrap());
        let flat = legacy::path(
            &directory,
            earlier.id,
            &receipt.record.holder,
            ReceiptKind::Exact,
        );
        assert!(
            legacy::read(&flat)
                .unwrap()
                .unwrap()
                .recognizes(source_digest(&earlier).unwrap())
        );
    }

    #[test]
    fn holder_retry_replaces_unsettled_proof_after_adoption() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let original = super::super::tests::recovery().source;
        let mut adopted = original.clone();
        adopted.proof.as_mut().unwrap().host_incarnation = "adopted".into();
        let first = receipt_for(&original, 42);
        let mut retry = receipt_for(&adopted, 42);
        retry.sources.push(source_digest(&original).unwrap());
        assert_eq!(first.record, retry.record);

        let mut store = Store::writer(directory.path()).unwrap();
        assert!(store.publish(&first, ReceiptKind::Exact).unwrap());
        assert!(store.publish(&retry, ReceiptKind::Exact).unwrap());
        let matched = store
            .owner(
                &retry.record.boot,
                retry.record.terminal,
                &retry.record.holder,
                ReceiptKind::Exact,
            )
            .unwrap()
            .unwrap();
        assert_eq!(matched.proof, retry.proof);
        for source in [&original, &adopted] {
            let receipts = store
                .source(
                    &retry.record.boot,
                    source.id,
                    source_digest(source).unwrap(),
                )
                .unwrap();
            assert!(receipts.len() == 1 && receipts[0].0.proof == retry.proof);
        }
    }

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
            codex_parked: None,
        };
        let boot = receipt.proof.boot_id.clone();
        let mut store = Store::writer(directory.path()).unwrap();
        let inspect = |source: &crate::chat::Session| {
            inspect_closed_source_in(source, &boot, directory.path()).unwrap()
        };
        assert!(!inspect(&source));
        store
            .insert([(receipt.clone(), ReceiptKind::Exact)])
            .unwrap();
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
        store.remove(&receipt.record, ReceiptKind::Exact).unwrap();
        receipt.paired_closed = false;
        store.insert([(receipt, ReceiptKind::Exact)]).unwrap();
        assert!(!inspect(&source));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn source_inspection_reads_only_exact_legacy_scope() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let directory = directory.path();
        let source = super::super::tests::recovery().source;
        let mut receipt = receipt_for(&source, 42);
        receipt.paired_closed = true;
        let flat = legacy::path(
            directory,
            source.id,
            &receipt.record.holder,
            ReceiptKind::Exact,
        );
        let unrelated = Process { pid: 11, start: 1 };
        fs::File::create(legacy::path(
            directory,
            source.id,
            &unrelated,
            ReceiptKind::Spared,
        ))
        .unwrap();
        save(&flat, &receipt).unwrap();
        assert!(inspect_closed_source_in(&source, &receipt.record.boot, directory).unwrap());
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
            codex_parked: None,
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

    #[test]
    fn legacy_index_sees_newly_exported_and_late_flat_receipts() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let directory = directory.path();
        let source = super::super::tests::recovery().source;
        let boot = &source.proof.as_ref().unwrap().boot_id;
        let receipt = receipt_for(&source, 100);

        // Warm Legacy::INDEX while the directory is empty.
        assert!(
            visit_source(
                directory,
                &source,
                boot,
                None,
                ReceiptKind::ORDINARY,
                |_, _| true,
            )
            .unwrap()
            .is_none()
        );

        // Export an indexed receipt to a flat file (as downgrade does) and
        // confirm the warm cache does not hide it.
        Store::writer(directory)
            .unwrap()
            .insert([(receipt.clone(), ReceiptKind::Exact)])
            .unwrap();
        export_close_receipts(directory, boot).unwrap();
        let (matched, kind) = visit_source(
            directory,
            &source,
            boot,
            None,
            ReceiptKind::ORDINARY,
            |_, _| true,
        )
        .unwrap()
        .expect("exported flat receipt must be visible after warm cache");
        assert_eq!(matched.record, receipt.record);
        assert!(kind == ReceiptKind::Exact);

        // Simulate an out-of-process / same-tick flat receipt written directly
        // without calling `save` or `Legacy::invalidate`.
        let late_source = super::super::tests::recovery().source;
        let late_receipt = receipt_for(&late_source, 101);
        assert!(
            visit_source(
                directory,
                &late_source,
                boot,
                None,
                ReceiptKind::ORDINARY,
                |_, _| true,
            )
            .unwrap()
            .is_none()
        );
        let late_path = legacy::path(
            directory,
            late_source.id,
            &late_receipt.record.holder,
            ReceiptKind::Exact,
        );
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&late_path)
            .unwrap();
        file.write_all(&serde_json::to_vec(&late_receipt).unwrap())
            .unwrap();
        drop(file);

        let (matched, kind) = visit_source(
            directory,
            &late_source,
            boot,
            None,
            ReceiptKind::ORDINARY,
            |_, _| true,
        )
        .unwrap()
        .expect("late flat receipt written outside save must not be hidden by Legacy::INDEX");
        assert_eq!(matched.record, late_receipt.record);
        assert!(kind == ReceiptKind::Exact);
    }

    #[test]
    fn dead_cross_role_holder_discovery_is_retired_without_touching_live_or_foreign_holders() {
        const STAGE: &str = "CAGENTS_NATIVE_CROSS_ROLE_RETIREMENT_TEST";
        if std::env::var_os(STAGE).is_none() {
            let directory = crate::test_fixture::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "chat::native_holder::cleanup::tests::dead_cross_role_holder_discovery_is_retired_without_touching_live_or_foreign_holders",
                    "--nocapture",
                ])
                .env(STAGE, "1")
                .env("XDG_RUNTIME_DIR", directory.path())
                .env("XDG_DATA_HOME", directory.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let boot = crate::daemon::read_boot_id().unwrap();
        let issued = HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("cross-role-owner"),
            boot_id: boot.clone(),
            host_incarnation: crate::model::HostIncarnation::new("prior-role"),
        };
        let proof = HostSessionProof {
            host_incarnation: crate::model::HostIncarnation::new("current-role"),
            ..issued.clone()
        };
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        let directory = registry::directory(Kind::Native).unwrap();
        crate::secure_file::prepare_private_directory(&directory).unwrap();

        let current = Process::read(std::process::id() as i32).unwrap();
        let dead_holder = Process {
            pid: current.pid,
            start: current.start.wrapping_add(1),
        };
        let dead_root = Process {
            pid: current.pid,
            start: current.start.wrapping_add(2),
        };
        let cross_role_app = match crate::instance::APPLICATION_ID {
            "dev.cagents.Cagents" => "dev.cagents.Cagents.Browserless",
            "dev.cagents.Cagents.Browserless" => "dev.cagents.Cagents",
            development => development,
        };
        let make_source = |thread: &str| {
            let mut source = super::super::tests::recovery().source;
            source.proof = Some(issued.clone());
            source.owned_codex_listener.as_mut().unwrap().allocator = issued.clone();
            source.launch.session_id = Some(thread.into());
            source.native_continuity = crate::chat::NativeContinuity::Durable {
                provider_version: "0.157.1".into(),
            };
            source
        };
        let make_record =
            |terminal: TerminalId, application: &str, holder: Process, root: Process| {
                #[cfg(target_os = "macos")]
                let build = {
                    let mut build = registry::BuildIdentity::current(Kind::Native);
                    build.capabilities.push(SCOPED_SPARE.into());
                    build
                };
                #[cfg(not(target_os = "macos"))]
                let build = registry::BuildIdentity::current(Kind::Native);
                Record {
                    version: 4,
                    build: Some(build),
                    kind: Kind::Native,
                    application: application.into(),
                    boot: boot.clone(),
                    terminal,
                    holder,
                    root,
                }
            };

        // 1. Dead cross-role holder died after publishing a receipt and before
        // retiring its socket and discovery record.
        let source = make_source("cross-role-dead");
        let record = make_record(
            source.id,
            cross_role_app,
            dead_holder.clone(),
            dead_root.clone(),
        );
        #[cfg(target_os = "linux")]
        let parked = {
            let account = crate::account::scope::LaunchAccountScope {
                provider: crate::agent::Provider::Codex,
                canonical_home: directory.clone(),
                device: 1,
                inode: 2,
                registered_id: None,
                purge_ids: vec![],
            };
            super::super::CodexParkedLaunch::capture(&account, &Default::default()).park(
                "cross-role-dead".into(),
                Some("fixture-model".into()),
                Some("medium".into()),
                serde_json::from_value(serde_json::json!({
                    "approval": "on-request",
                    "sandbox": {"type": "workspaceWrite"},
                    "service_tier": null
                }))
                .unwrap(),
            )
        };
        let receipt = Receipt {
            record: record.clone(),
            proof: issued.clone(),
            sources: vec![source_digest(&source).unwrap()],
            archive_head: None,
            paired_closed: true,
            paired_holder: None,
            #[cfg(target_os = "linux")]
            codex_parked: Some(parked.clone()),
            #[cfg(not(target_os = "linux"))]
            codex_parked: None,
        };
        Store::writer(&directory)
            .unwrap()
            .insert([(receipt, ReceiptKind::Exact)])
            .unwrap();
        let socket = registry::socket(&directory, source.id);
        drop(registry::bind(&socket).unwrap());
        record.create(&directory).unwrap();

        assert_eq!(
            closed_source(&source, &proof).unwrap(),
            Some((record.clone(), true))
        );
        assert!(!socket.exists());
        assert!(registry::execution_record(&socket).unwrap().is_none());

        #[cfg(target_os = "linux")]
        {
            drop(registry::bind(&socket).unwrap());
            record.create(&directory).unwrap();
            assert_eq!(parked_codex_source(&source, &proof).unwrap(), Some(parked));
            assert!(!socket.exists());
            assert!(registry::execution_record(&socket).unwrap().is_none());
        }

        // Detached::release_receipt also retires a dead cross-role holder's
        // stale discovery after authenticating OriginalRole.
        drop(registry::bind(&socket).unwrap());
        record.create(&directory).unwrap();
        let detached = Detached {
            record: record.clone(),
            source: source.clone(),
            proof: proof.clone(),
            original_role: registry::OriginalRole::authenticated(&record, &issued, &proof).unwrap(),
            server_process: None,
            receipt_proof: issued.clone(),
        };
        assert!(
            detached
                .release_receipt(true, DetachedWork::Stop, None)
                .unwrap()
        );
        assert!(!socket.exists());
        assert!(registry::execution_record(&socket).unwrap().is_none());

        // 2. Live cross-role holder must remain completely untouched.
        let live_source = make_source("cross-role-live");
        let live_record = make_record(
            live_source.id,
            cross_role_app,
            current.clone(),
            dead_root.clone(),
        );
        let live_receipt = Receipt {
            record: live_record.clone(),
            proof: issued.clone(),
            sources: vec![source_digest(&live_source).unwrap()],
            archive_head: None,
            paired_closed: true,
            paired_holder: None,
            codex_parked: None,
        };
        Store::writer(&directory)
            .unwrap()
            .insert([(live_receipt, ReceiptKind::Exact)])
            .unwrap();
        let live_socket = registry::socket(&directory, live_source.id);
        let _live_listener = registry::bind(&live_socket).unwrap();
        live_record.create(&directory).unwrap();
        assert!(closed_source(&live_source, &proof).unwrap().is_none());
        assert_eq!(
            registry::execution_record(&live_socket).unwrap(),
            Some(live_record)
        );
        assert!(live_socket.exists());

        // 3. Dead cross-role holder whose socket is served by a live listener
        // (e.g. a successor binding before replacing discovery) stays untouched.
        let listening_source = make_source("cross-role-listening");
        let listening_record = make_record(
            listening_source.id,
            cross_role_app,
            dead_holder.clone(),
            dead_root.clone(),
        );
        let listening_receipt = Receipt {
            record: listening_record.clone(),
            proof: issued.clone(),
            sources: vec![source_digest(&listening_source).unwrap()],
            archive_head: None,
            paired_closed: true,
            paired_holder: None,
            codex_parked: None,
        };
        Store::writer(&directory)
            .unwrap()
            .insert([(listening_receipt, ReceiptKind::Exact)])
            .unwrap();
        let listening_socket = registry::socket(&directory, listening_source.id);
        let _listening = registry::bind(&listening_socket).unwrap();
        listening_record.create(&directory).unwrap();
        assert!(closed_source(&listening_source, &proof).unwrap().is_none());
        assert_eq!(
            registry::execution_record(&listening_socket).unwrap(),
            Some(listening_record)
        );
        assert!(listening_socket.exists());

        // 4. Foreign unrelated application must never be touched.
        let foreign_source = make_source("foreign-dead");
        let foreign_record = make_record(
            foreign_source.id,
            "another.installation",
            dead_holder,
            dead_root,
        );
        let foreign_receipt = Receipt {
            record: foreign_record.clone(),
            proof: issued,
            sources: vec![source_digest(&foreign_source).unwrap()],
            archive_head: None,
            paired_closed: true,
            paired_holder: None,
            codex_parked: None,
        };
        Store::writer(&directory)
            .unwrap()
            .insert([(foreign_receipt, ReceiptKind::Exact)])
            .unwrap();
        let foreign_socket = registry::socket(&directory, foreign_source.id);
        drop(registry::bind(&foreign_socket).unwrap());
        foreign_record.create(&directory).unwrap();
        assert!(closed_source(&foreign_source, &proof).unwrap().is_none());
        assert_eq!(
            registry::execution_record(&foreign_socket).unwrap(),
            Some(foreign_record)
        );
        assert!(foreign_socket.exists());

        // 5. A replacement record for `source` is still rejected and preserved.
        let successor = make_record(
            source.id,
            crate::instance::APPLICATION_ID,
            current.clone(),
            current,
        );
        successor.create(&directory).unwrap();
        assert!(
            closed_source(&source, &proof)
                .unwrap_err()
                .contains("replacement")
        );
        assert_eq!(
            registry::execution_record(&socket).unwrap(),
            Some(successor)
        );
    }
}
