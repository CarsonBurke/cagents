//! One update's causal authority to recover its own incomplete preparation.
//!
//! A Prepared checkpoint is never replay permission. This receipt identifies
//! bytes written by an acknowledged prepare while the same update and window
//! fences remain held. Its only startup action is adopting existing owners.
#[cfg(any(feature = "host", test))]
mod retention;
#[cfg(target_os = "macos")]
mod runtime_journal;
pub mod verified;
#[cfg(feature = "host")]
pub use retention::collect_superseded;

use super::handoff::Phase;
use crate::digest::{DigestWriter, hex, sha256_hex};
use crate::{
    chat::Session,
    daemon::lease_handoff::LeaseHandoff,
    instance::UiUpdateGuard,
    model::{HostSessionProof, TerminalId, TerminalSession},
    update::impact::{DaemonImpact, SessionKind},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    ops::{Deref, DerefMut},
    os::{
        fd::{AsRawFd, BorrowedFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        },
    },
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex, OnceLock},
};
#[cfg(target_os = "linux")]
use std::{os::fd::FromRawFd, os::unix::process::CommandExt};

pub(crate) const RECOVERY_FD_ENV: &str = "CAGENTS_UPDATE_RECOVERY_FD";
const ENV: &str = RECOVERY_FD_ENV;
#[cfg(target_os = "linux")]
const LEGACY_FD: i32 = 189;
#[cfg(target_os = "linux")]
const RECEIPT_FD: i32 = 193;
#[cfg(target_os = "linux")]
const WORKER_FD: i32 = 194;
#[cfg(target_os = "linux")]
const FENCE_FD: i32 = 195;
#[cfg(target_os = "linux")]
const DAEMON_FD: i32 = 196;
#[cfg(target_os = "linux")]
pub(crate) const RECEIPT_DESCRIPTORS: [i32; 5] =
    [RECEIPT_FD, WORKER_FD, FENCE_FD, DAEMON_FD, LEGACY_FD];
#[cfg(target_os = "macos")]
pub(crate) const STANDBY_RECEIPT_DESCRIPTORS: usize = 3;
#[cfg(target_os = "macos")]
pub(crate) const STANDBY_RECEIPT_LIMIT: usize = LIMIT as usize;
const ORIGINAL_WORKER_FD: i32 = 198;
const LIMIT: u64 = 16 * 1024 * 1024;
const SNAPSHOT_LIMIT: usize = 8 * 1024 * 1024;
#[cfg(target_os = "linux")]
const SEALS: i32 = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
static INHERITED: OnceLock<io::Result<Mutex<Option<Inherited>>>> = OnceLock::new();

mod census;
#[allow(unused_imports)]
use census::{CAPTURE_COMPACTION, FIT_MARGIN, encoded_size, same_captured_terminal};
pub use census::{Census, SnapshotCapture, StoredCensus};
mod ready_admission;
#[cfg(all(target_os = "macos", feature = "host"))]
pub use ready_admission::ReadyAdmission;
#[allow(unused_imports)]
pub(crate) use ready_admission::*;
#[cfg(all(target_os = "macos", feature = "host", feature = "test-support"))]
#[doc(hidden)]
pub mod ready_rehearsal;
mod retirement;
#[cfg(any(test, feature = "test-support"))]
pub use retirement::archive_test_hook;
#[cfg(any(feature = "host", test))]
pub use retirement::archived_discovery;
#[allow(unused_imports)]
pub(crate) use retirement::*;
pub use retirement::{ArchiveProof, archived_proof};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Authority {
    version: u16,
    #[serde(default)]
    origin: Origin,
    job: String,
    request_identity: String,
    job_request_hash: String,
    #[serde(default)]
    reviewed: Option<DaemonImpact>,
    source: HostSessionProof,
    census: StoredCensus,
    #[serde(default)]
    windows: Vec<String>,
    expected: Vec<(SessionKind, TerminalId)>,
    checkpoint_path: PathBuf,
    checkpoint_hash: String,
    worker_path: PathBuf,
    fence_path: PathBuf,
    legacy_path: PathBuf,
    daemon_path: PathBuf,
    target: PathBuf,
    target_hash: String,
}

#[cfg(any(all(target_os = "macos", feature = "host"), test))]
impl Authority {
    fn same_evidence(&self, other: &Self) -> bool {
        self == other && self.census.same_bytes(&other.census).unwrap_or(false)
    }
}

/// Disk evidence alone never grants the automatic prepare/ACK authority.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Origin {
    #[default]
    AcknowledgedPrepare,
    ExplicitRecovery {
        checkpoint: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CapturedCensus {
    #[serde(default)]
    producer: Option<CaptureProducer>,
    source: HostSessionProof,
    #[serde(default)]
    checkpoint_hash: Option<String>,
    census: StoredCensus,
    windows: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "origin", rename_all = "snake_case", deny_unknown_fields)]
enum CaptureProducer {
    Proposed {
        job: String,
        request_hash: String,
    },
    Acknowledged {
        job: String,
        request_hash: String,
    },
    ExplicitCensus {
        transaction: String,
        census_hash: String,
    },
}

impl CaptureProducer {
    fn valid(&self) -> bool {
        let (job, hash) = match self {
            Self::Proposed { .. } => return false,
            Self::Acknowledged { job, request_hash } => (job, request_hash),
            Self::ExplicitCensus {
                transaction,
                census_hash,
            } => (transaction, census_hash),
        };
        uuid::Uuid::parse_str(job).is_ok()
            && hash.len() == 64
            && hash
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }
}

/// Read-only retained evidence, never permission to replay or start a provider.
#[derive(Clone, Debug)]
pub(crate) struct PendingRecovery {
    pub source: HostSessionProof,
    pub checkpoint_hash: String,
    pub census: StoredCensus,
    pub windows: Vec<String>,
    pub original_census_complete: bool,
    producer: Option<CaptureProducer>,
    checkpoint_path: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManualRequest {
    version: u16,
    job: String,
    checkpoint: String,
    source: HostSessionProof,
    target: PathBuf,
    target_hash: String,
    census_hash: String,
    windows: Vec<String>,
}

impl ManualRequest {
    /// The original checkpoint remains immutable across recovery attempts.
    /// A synced request recorded before a close keeps that window in scope
    /// even if the coordinator died before the successor claimed custody.
    fn carried_windows(&self, state: &Path) -> Result<BTreeSet<String>, String> {
        let mut carried = BTreeSet::new();
        for entry in fs::read_dir(state).map_err(|error| error.to_string())? {
            let entry = entry.map_err(|error| error.to_string())?;
            let name = entry.file_name();
            let Some(job) = name.to_str().and_then(|name| name.strip_suffix(".request")) else {
                continue;
            };
            if uuid::Uuid::parse_str(job).is_err() {
                continue;
            }
            let Ok(Some(bytes)) = read_checkpoint(&entry.path()) else {
                continue;
            };
            let Ok(prior) = serde_json::from_slice::<Self>(&bytes) else {
                continue;
            };
            if prior.version == self.version
                && prior.job == job
                && prior.checkpoint == self.checkpoint
                && prior.source == self.source
                && prior.target == self.target
                && prior.target_hash == self.target_hash
                && prior.census_hash == self.census_hash
            {
                if !valid_recovery_windows(&prior.windows) {
                    return Err("An earlier recovery recorded invalid window slots".into());
                }
                carried.extend(
                    prior
                        .windows
                        .into_iter()
                        .filter(|slot| !self.windows.contains(slot)),
                );
            }
        }
        Ok(carried)
    }
}

/// A restored terminal's source/relaunch lineage is bounded by the complete
/// checkpoint (8 MiB). Budget its published descriptor, paired sessions and
/// current chats as well as the receipt itself before asking for shutdown.
/// Incidental output/title/activity metadata is never retained as proof.
const FUTURE_METADATA: usize = 1024 * 1024;
const PREPARATION_LIMIT: usize = LIMIT as usize - SNAPSHOT_LIMIT - FUTURE_METADATA;

fn preflight_preparation_size(
    authority: &Authority,
    prepared: Option<&[u8]>,
) -> Result<(), String> {
    let mut limit = PREPARATION_LIMIT;
    if let Some(bytes) = prepared {
        let checkpoint: CheckpointIndex =
            serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
        // A retained chat can recover a console from its holder even if the
        // checkpoint's descriptor has none. Use the extra room for immutable
        // evidence only when this Prepared checkpoint enables no adoption.
        if checkpoint.terminals.is_empty()
            && checkpoint.carried.is_empty()
            && checkpoint
                .chats
                .iter()
                .all(|chat| !chat.source.native_continuity.retains_provider())
        {
            limit = LIMIT as usize - FUTURE_METADATA;
        }
    }
    let size = preparation_size(authority)?;
    if size > limit {
        return Err(format!(
            "Recovery evidence exceeds its {limit}-byte limit; the source was not prepared"
        ));
    }
    Ok(())
}

/// Count the complete receipt plus more owner bookkeeping than any valid
/// outcome can contain. Leave room for the two future Linux paths (including
/// JSON escaping), hashes, successor identifiers and record field names.
fn preparation_size(authority: &Authority) -> Result<usize, String> {
    let terminals: Vec<_> = authority.census.terminal_ids().into_iter().collect();
    let chats: Vec<_> = authority.census.chats.iter().map(|chat| chat.id).collect();
    let sources: Vec<_> = authority
        .census
        .terminals
        .iter()
        .chain(
            authority
                .census
                .chats
                .iter()
                .filter_map(|chat| chat.terminal.as_deref()),
        )
        .collect();
    encoded_size(
        &(
            authority,
            &terminals,
            &terminals,
            &chats,
            &chats,
            &sources,
            &sources,
            &authority.census.chats,
            &authority.source,
            &authority.census.chats,
            &authority.census.chats,
        ),
        usize::MAX,
    )
}

/// The largest path a receipt can name: Linux `PATH_MAX`.
const PATH_RESERVE: usize = 4096;

impl Authority {
    /// The receipt a preparation of `census` would write, with every path at
    /// its largest. Only its encoded size is used, to fit pages beforehand.
    fn provisional(
        source: &HostSessionProof,
        reviewed: &DaemonImpact,
        windows: &[String],
        census: &Census,
    ) -> Self {
        let path = || PathBuf::from("x".repeat(PATH_RESERVE));
        let hash = || "0".repeat(64);
        Self {
            version: 1,
            origin: Origin::AcknowledgedPrepare,
            job: uuid::Uuid::nil().to_string(),
            request_identity: hash(),
            job_request_hash: hash(),
            reviewed: Some(reviewed.clone()),
            source: source.clone(),
            census: census.clone().into(),
            windows: windows.to_vec(),
            expected: checkpointed_owners(reviewed),
            checkpoint_path: path(),
            checkpoint_hash: hash(),
            worker_path: path(),
            fence_path: path(),
            legacy_path: path(),
            daemon_path: path(),
            target: path(),
            target_hash: hash(),
        }
    }
}

/// One fixed limit on evidence that carries the census: what its identity
/// and ownership part needs with every transcript page empty.
#[derive(Clone, Copy, Debug)]
struct Bound {
    needed: usize,
    limit: usize,
    /// Whether transcript pages share this limit unshortened.
    carries_pages: bool,
}

impl Bound {
    fn pages(needed: usize, limit: usize) -> Self {
        Self {
            needed,
            limit,
            carries_pages: true,
        }
    }

    /// Later JSON differences, such as the small fields a receipt gains
    /// after acknowledgement, stay within this margin.
    fn reserved(&self) -> usize {
        self.needed.saturating_add(FIT_MARGIN)
    }

    fn fits(&self) -> bool {
        self.reserved() <= self.limit
    }

    /// Bytes transcript pages may use within this bound.
    fn room(&self) -> usize {
        if self.carries_pages {
            self.limit.saturating_sub(self.reserved())
        } else {
            usize::MAX
        }
    }

    /// How many of `chats` to close for this bound to fit, estimated from
    /// their average share; `base` is what it needs without any chat. None
    /// when closing chats alone cannot make it fit.
    fn chats_to_close(&self, chats: usize, base: usize) -> Option<usize> {
        let excess = self.reserved().saturating_sub(self.limit);
        let per_chat = self.needed.saturating_sub(base) / chats.max(1);
        (per_chat > 0 && base.saturating_add(FIT_MARGIN) <= self.limit)
            .then(|| excess.div_ceil(per_chat).min(chats))
    }

    fn refusal(&self, chats: usize, close: Option<usize>) -> String {
        let advice = match close {
            Some(close) => format!("Close at least {close} of them you no longer need"),
            None => "Close terminals and chats you no longer need".to_owned(),
        };
        // Approved interruptions may already have ended turns, so say only
        // what holds either way.
        format!(
            "This background service has {chats} open chats, more than an update can record safely: even with \
             their saved transcript pages left empty, their recovery evidence needs {} KiB of its \
             {} KiB limit. {advice}, then run the update again. Nothing was prepared and no chat \
             was closed; the running background service keeps serving them.",
            self.reserved().div_ceil(1024),
            self.limit / 1024,
        )
    }
}

/// Retain only the immutable allocation/lineage and serving ownership fields
/// used by the proof reader. Output and attachment metadata can keep changing.
#[cfg(feature = "host")]
pub fn proof_terminal_descriptor(
    mut descriptor: crate::terminal_ipc::TerminalDescriptor,
) -> crate::terminal_ipc::TerminalDescriptor {
    descriptor.generation = 0;
    descriptor.event_sequence = 0;
    descriptor.oldest_event_sequence = 0;
    descriptor.attached = false;
    descriptor.transcript = None;
    descriptor.activity = None;
    descriptor.agent_activity = None;
    descriptor.title = None;
    descriptor
}

pub(crate) struct Preparation {
    authority: Authority,
    worker: File,
    fence: File,
    legacy: File,
}

pub(crate) struct CapturedPreparation(Preparation);

#[cfg(target_os = "macos")]
enum StandbyCheckpoint {
    Prepared,
    /// Keep the original Ready inode alive until standby custody settles.
    Ready(File),
}

pub(crate) struct Receipt {
    #[cfg(target_os = "linux")]
    receipt: File,
    #[cfg(target_os = "macos")]
    checkpoint: StandbyCheckpoint,
    worker: File,
    fence: File,
    legacy: File,
    daemon: Option<File>,
    authority: Authority,
}

#[derive(Debug, Default)]
pub(crate) struct RecoveryOutcome {
    pub paused_terminals: Vec<TerminalId>,
    pub paused_chats: Vec<TerminalId>,
    pub adopted_chats: Vec<TerminalId>,
}

#[cfg(any(target_os = "linux", feature = "host"))]
#[derive(Debug)]
struct Inherited {
    #[cfg(target_os = "linux")]
    receipt: File,
    #[cfg(target_os = "macos")]
    authority: Option<Authority>,
    worker: File,
    fence: File,
    legacy: File,
    daemon: File,
}

#[cfg(all(target_os = "macos", not(feature = "host")))]
struct Inherited;

#[cfg(feature = "host")]
#[derive(Debug)]
struct Continuity {
    inherited: Inherited,
    paths: [PathBuf; 4],
}

#[derive(Deserialize)]
struct CheckpointIndex {
    version: u16,
    proof: HostSessionProof,
    #[serde(deserialize_with = "checkpoint_phase_from_string")]
    phase: Phase,
    terminals: Vec<TerminalSource>,
    #[serde(default)]
    carried: Vec<TerminalSource>,
    chats: Vec<ChatSource>,
}

fn checkpoint_phase_from_string<'de, D>(deserializer: D) -> Result<Phase, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let phase = String::deserialize(deserializer)?;
    Phase::deserialize(serde::de::value::StrDeserializer::new(&phase))
}

#[derive(Deserialize)]
struct TerminalSource {
    source: TerminalSession,
}
#[derive(Deserialize)]
struct ChatSource {
    source: Session,
    launch: crate::chat::Launch,
}

fn capture_path(checkpoint: &Path, source: &HostSessionProof) -> Result<PathBuf, String> {
    let hash = digest(&serde_json::to_vec(source).map_err(|e| e.to_string())?);
    Ok(checkpoint.with_file_name(format!("daemon-upgrade.capture.{hash}.json")))
}

fn bound_capture_path(checkpoint: &Path, hash: &str) -> PathBuf {
    checkpoint.with_file_name(format!("daemon-upgrade.capture-checkpoint.{hash}.json"))
}

/// Reporting-only evidence for an earlier worker that did not record its
/// dispositions. The Accepted handoff supplies the exact original scope.
#[cfg(target_os = "linux")]
pub(crate) fn acknowledged_conversation_census(
    checkpoint: &Path,
    checkpoint_hash: &str,
    source: &HostSessionProof,
    job: &str,
    request_hash: &str,
) -> Result<Option<StoredCensus>, String> {
    if !valid_hash(checkpoint_hash) {
        return Err("Invalid acknowledged checkpoint hash".into());
    }
    let Some(bytes) = read_checkpoint(&bound_capture_path(checkpoint, checkpoint_hash))? else {
        return Ok(None);
    };
    let capture: CapturedCensus = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if capture.source != *source
        || capture.checkpoint_hash.as_deref() != Some(checkpoint_hash)
        || !matches!(capture.producer, Some(CaptureProducer::Acknowledged {job: captured, request_hash: hash})
            if captured == job && hash == request_hash)
    {
        return Err("The original chat census belongs to a different update".into());
    }
    capture.census.validate_capture(source)?;
    Ok(Some(capture.census))
}

fn persist_bound_capture(checkpoint: &Path, capture: &CapturedCensus) -> Result<(), String> {
    let hash = capture
        .checkpoint_hash
        .as_deref()
        .ok_or("Recovery capture has no exact checkpoint binding")?;
    if !capture
        .producer
        .as_ref()
        .is_some_and(CaptureProducer::valid)
    {
        return Err("Recovery capture has no exact original producer".into());
    }
    let path = bound_capture_path(checkpoint, hash);
    let bytes = serde_json::to_vec(capture).map_err(|e| e.to_string())?;
    if let Some(previous) = read_checkpoint(&path)? {
        if previous == bytes {
            return Ok(());
        }
        return Err("Different full original census evidence is already bound to this checkpoint; nothing was overwritten".into());
    }
    if bytes.len() as u64 > LIMIT {
        return Err("Bound recovery census exceeds its private size limit".into());
    }
    let parent = path.parent().ok_or("Recovery capture has no parent")?;
    let temporary = parent.join(format!(".bound-recovery-capture-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&temporary)
            .map_err(|e| e.to_string())?;
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|e| e.to_string())?;
        // Publish complete bytes atomically without ever replacing a prior
        // binding. A failed write cannot strand a partial bound-census file.
        rename_noreplace(&temporary, &path)
            .map_err(|error| format!("Could not publish immutable recovery census: {error}"))?;
        File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|e| e.to_string())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

/// Where [`persist_capture`] writes `capture` and what, or why it cannot.
fn capture_bytes(
    checkpoint: &Path,
    capture: &CapturedCensus,
) -> Result<(PathBuf, Vec<u8>), String> {
    let path = capture_path(checkpoint, &capture.source)?;
    let bytes = serde_json::to_vec(capture).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > LIMIT {
        return Err("Original recovery census exceeds its private size limit".into());
    }
    Ok((path, bytes))
}

fn persist_capture(checkpoint: &Path, capture: &CapturedCensus) -> Result<(), String> {
    let (path, bytes) = capture_bytes(checkpoint, capture)?;
    let parent = path.parent().ok_or("Recovery capture has no directory")?;
    let temporary = parent.join(format!(".recovery-capture-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&temporary)
            .map_err(|e| e.to_string())?;
        file.write_all(&bytes).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        // Called only with no checkpoint and the continuous worker/UI fences.
        // Replacing an abandoned *capture* never replaces checkpoint authority.
        fs::rename(&temporary, &path).map_err(|e| e.to_string())?;
        File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|e| e.to_string())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

pub(crate) const EARLIER_CHECKPOINT_PRESENT: &str = "An earlier upgrade checkpoint already exists. Its bytes were preserved and this update did not prepare the source; resolve that checkpoint before attempting another preparation.";

/// What [`capture_before_floor`] would refuse of `census` that the update
/// can know before it interrupts anything: an earlier checkpoint still
/// present, evidence that cannot be retained or is too large, or a missing
/// request. It writes no capture; as the capture itself would, it completes
/// a checkpoint archival an interrupted helper left unfinished.
pub(crate) fn preflight_capture(
    source: &HostSessionProof,
    census: &Census,
    guard: &UiUpdateGuard,
    state: &Path,
    job: &str,
) -> Result<(), String> {
    let store = super::handoff::Store::discover()?;
    preflight_capture_at(
        &store.path,
        source,
        census,
        guard.prepared_window_slots(),
        state,
        job,
    )
}

fn preflight_capture_at(
    checkpoint: &Path,
    source: &HostSessionProof,
    census: &Census,
    windows: &[String],
    state: &Path,
    job: &str,
) -> Result<(), String> {
    let capture = floor_capture(checkpoint, source, census, windows, state, job)?;
    capture_bytes(checkpoint, &capture).map(drop)
}

/// The capture [`capture_before_floor`] retains, once nothing refuses it.
fn floor_capture(
    checkpoint: &Path,
    source: &HostSessionProof,
    census: &Census,
    windows: &[String],
    state: &Path,
    job: &str,
) -> Result<CapturedCensus, String> {
    require_absent_checkpoint(checkpoint)?;
    census.validate_capture(source)?;
    Ok(CapturedCensus {
        producer: Some(CaptureProducer::Proposed {
            job: job.into(),
            request_hash: digest(
                &read_checkpoint(&state.join(format!("{job}.request")))?
                    .ok_or("Original update request disappeared before census capture")?,
            ),
        }),
        source: source.clone(),
        checkpoint_hash: None,
        census: census.clone().into(),
        windows: windows.to_vec(),
    })
}

/// Durable full original scope before either legacy floor closure or prepare.
/// This grants no automatic recovery authority and never changes a checkpoint.
pub(crate) fn capture_before_floor(
    source: &HostSessionProof,
    census: &Census,
    guard: &UiUpdateGuard,
    state: &Path,
    job: &str,
) -> Result<(), String> {
    let store = super::handoff::Store::discover()?;
    let capture = floor_capture(
        &store.path,
        source,
        census,
        guard.prepared_window_slots(),
        state,
        job,
    )?;
    persist_capture(&store.path, &capture)
}

impl PendingRecovery {
    /// Read-only job routing, never acknowledgement or automatic recovery
    /// authority. Callers still bind the job's source and immutable request.
    pub(crate) fn matches_retained_job(
        &self,
        job: &str,
        request_bytes: &[u8],
        census_bytes: &[u8],
    ) -> bool {
        match self.producer.as_ref() {
            Some(CaptureProducer::Proposed {
                job: captured,
                request_hash,
            })
            | Some(CaptureProducer::Acknowledged {
                job: captured,
                request_hash,
            }) => captured == job && *request_hash == digest(request_bytes),
            Some(CaptureProducer::ExplicitCensus {
                transaction,
                census_hash,
            }) => transaction == job && *census_hash == digest(census_bytes),
            None => !self.original_census_complete,
        }
    }
    pub(crate) fn inspect() -> Result<Option<Self>, String> {
        let store = super::handoff::Store::discover()?;
        Self::inspect_at(&store.path)
    }

    /// Recover the original scope of an already archived request. This is for
    /// verifying its serving successor, with no authority to start a daemon.
    pub(crate) fn inspect_archived(hash: &str, target: &Path) -> Result<Option<Self>, String> {
        let Some(store) = super::handoff::Store::existing()? else {
            return Ok(None);
        };
        Self::inspect_archived_at(&store.path, hash, target)
    }

    fn inspect_archived_at(
        canonical: &Path,
        hash: &str,
        target: &Path,
    ) -> Result<Option<Self>, String> {
        if read_checkpoint(canonical)?.is_some() {
            return Ok(None);
        }
        let Some(archive) = archived_proof(canonical, target)? else {
            return Ok(None);
        };
        if archive.checkpoint_sha256 != hash {
            return Ok(None);
        }
        let original = Self::inspect_at(&archive.archive_path)?
            .ok_or("The exact archived Prepared checkpoint disappeared")?;
        if original.checkpoint_hash != hash {
            return Err("The archived Prepared checkpoint changed during inspection".into());
        }
        Ok(Some(original))
    }

    fn inspect_at(path: &Path) -> Result<Option<Self>, String> {
        let Some(bytes) = read_checkpoint(path)? else {
            return Ok(None);
        };
        let checkpoint: CheckpointIndex =
            serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if checkpoint.phase == Phase::Ready {
            return Ok(None);
        }
        if !(1..=5).contains(&checkpoint.version)
            || checkpoint.phase != Phase::Prepared
            || !checkpoint.proof.is_complete()
            || checkpoint.terminals.len() + checkpoint.carried.len() > super::handoff::MAX_TERMINALS
            || checkpoint.chats.len() > super::handoff::MAX_CHATS
        {
            return Err(
                "Retained checkpoint is not a bounded Prepared source; it was preserved".into(),
            );
        }
        let captured = read_checkpoint(&bound_capture_path(path, &digest(&bytes)))?
            .map(|bytes| {
                serde_json::from_slice::<CapturedCensus>(&bytes).map_err(|e| e.to_string())
            })
            .transpose()?;
        let complete = captured.is_some();
        let producer = captured
            .as_ref()
            .and_then(|capture| capture.producer.clone());
        let (census, windows) = match captured {
            Some(capture)
                if capture.source == checkpoint.proof
                    && capture
                        .checkpoint_hash
                        .as_ref()
                        .is_some_and(|hash| *hash == digest(&bytes))
                    && capture
                        .producer
                        .as_ref()
                        .is_some_and(CaptureProducer::valid) =>
            {
                (capture.census, capture.windows)
            }
            Some(_) => return Err("Retained census belongs to another preparation source".into()),
            None => {
                let census = Census {
                    terminals: checkpoint
                        .terminals
                        .iter()
                        .chain(&checkpoint.carried)
                        .map(|terminal| terminal.source.clone())
                        .collect(),
                    chats: checkpoint
                        .chats
                        .iter()
                        .map(|chat| {
                            let mut source = chat.source.clone();
                            source.launch.session_id.clone_from(&chat.launch.session_id);
                            source
                        })
                        .collect(),
                    ..Default::default()
                };
                (census.into(), Vec::new())
            }
        };
        let pending = Self {
            source: checkpoint.proof,
            checkpoint_hash: digest(&bytes),
            census,
            windows,
            original_census_complete: complete,
            producer,
            checkpoint_path: path.to_owned(),
        };
        pending.validate(&bytes)?;
        Ok(Some(pending))
    }

    fn validate(&self, bytes: &[u8]) -> Result<(), String> {
        super::handoff::validate_checkpoint_at(&self.checkpoint_path, bytes)?;
        let terminals: BTreeSet<_> = self.census.terminals.iter().map(|item| item.id).collect();
        let chats: BTreeSet<_> = self.census.chats.iter().map(|item| item.id).collect();
        if terminals.len() != self.census.terminals.len()
            || chats.len() != self.census.chats.len()
            || terminals.len() > super::handoff::MAX_TERMINALS
            || chats.len() > super::handoff::MAX_CHATS
            || self
                .census
                .terminals
                .iter()
                .any(|item| item.continuity.live_proof().as_ref() != Some(&self.source))
            || self.census.chats.iter().any(|item| {
                item.proof.as_ref() != Some(&self.source)
                    || item.terminal.as_ref().is_some_and(|paired| {
                        paired.continuity.live_proof().as_ref() != Some(&self.source)
                            || self
                                .census
                                .terminals
                                .iter()
                                .any(|known| known.id == paired.id && !same_terminal(known, paired))
                    })
            })
            || !valid_recovery_windows(&self.windows)
        {
            return Err(
                "Retained recovery census has duplicate, foreign or unbounded original owners"
                    .into(),
            );
        }
        if validate_checkpoint(&self.authority(), bytes)? != Phase::Prepared
            || digest(bytes) != self.checkpoint_hash
        {
            return Err(
                "The explicitly selected Prepared checkpoint changed; nothing was started".into(),
            );
        }
        Ok(())
    }

    fn authority(&self) -> Authority {
        Authority {
            version: 1,
            origin: Origin::ExplicitRecovery {
                checkpoint: self.checkpoint_hash.clone(),
            },
            job: String::new(),
            request_identity: String::new(),
            job_request_hash: String::new(),
            reviewed: None,
            source: self.source.clone(),
            census: self.census.clone(),
            windows: self.windows.clone(),
            expected: Vec::new(),
            checkpoint_path: self.checkpoint_path.clone(),
            checkpoint_hash: self.checkpoint_hash.clone(),
            worker_path: PathBuf::new(),
            fence_path: PathBuf::new(),
            legacy_path: PathBuf::new(),
            daemon_path: PathBuf::new(),
            target: PathBuf::new(),
            target_hash: String::new(),
        }
    }

    pub(crate) fn command(&self, candidate_cli: &Path, census: Option<&Path>) -> String {
        fn quoted(path: &Path) -> String {
            format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
        }
        let mut command = format!(
            "{} --no-start daemon recover-update --checkpoint {} --yes",
            quoted(candidate_cli),
            self.checkpoint_hash
        );
        if let Some(census) = census {
            command.push_str(&format!(" --census {}", quoted(census)));
        }
        command
    }

    /// A standalone installer has retained its complete pre-shutdown census.
    /// It is read-only scope evidence; the explicit hash+yes still grants the
    /// manual authority, and no disk artifact can mint automatic ACK authority.
    pub(crate) fn with_original_census(mut self, path: &Path) -> Result<Self, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Original {
            version: u8,
            transaction: String,
            source: Option<HostSessionProof>,
            terminals: Vec<TerminalSession>,
            chats: Vec<Session>,
            #[serde(default)]
            checkpoint_before: Option<String>,
        }
        let bytes = read_checkpoint(path)?.ok_or("The original installer census is unavailable")?;
        let original: Original = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if original.version != 1
            || uuid::Uuid::parse_str(&original.transaction).is_err()
            || original.source.as_ref() != Some(&self.source)
            || original.checkpoint_before.as_ref() == Some(&self.checkpoint_hash)
        {
            return Err(
                "The retained installer census does not identify this source preparation".into(),
            );
        }
        if self.original_census_complete {
            if self.census.terminals != original.terminals || self.census.chats != original.chats {
                return Err(
                    "A different complete original census is already bound to this checkpoint"
                        .into(),
                );
            }
            return Ok(self);
        }
        if let Some(bytes) = read_checkpoint(&capture_path(&self.checkpoint_path, &self.source)?)? {
            let capture: CapturedCensus =
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            if let Some(CaptureProducer::Proposed { job, request_hash }) = &capture.producer
                && *job == original.transaction
                && capture.source == self.source
                && capture.census.terminals == original.terminals
                && capture.census.chats == original.chats
                && let Some(request) = read_checkpoint(
                    &path
                        .parent()
                        .ok_or("Original census has no directory")?
                        .join(format!("{job}.request")),
                )?
                && digest(&request) == *request_hash
            {
                self.census = capture.census;
                self.windows = capture.windows;
            }
        }
        if self.census.terminals != original.terminals || self.census.chats != original.chats {
            self.census.terminals = original.terminals;
            self.census.chats = original.chats;
        }
        // A matching Proposed capture already carries the original bytes.
        // Derive its historical pages only for recovery.
        self.census.freeze().map_err(|error| error.to_string())?;
        self.producer = Some(CaptureProducer::ExplicitCensus {
            transaction: original.transaction,
            census_hash: digest(&bytes),
        });
        self.original_census_complete = true;
        let bytes =
            read_checkpoint(&self.checkpoint_path)?.ok_or("Recovery checkpoint disappeared")?;
        self.validate(&bytes)?;
        Ok(self)
    }

    pub(crate) fn retain_installer_census(path: &Path) -> Result<Option<Self>, String> {
        let Some(pending) = Self::inspect()? else {
            return Ok(None);
        };
        let pending = pending.with_original_census(path)?;
        pending.bind_manual_census()?;
        let bytes =
            read_checkpoint(&pending.checkpoint_path)?.ok_or("Recovery checkpoint disappeared")?;
        pending.validate(&bytes)?;
        Ok(Some(pending))
    }

    /// Presence is an irreversible-claim diagnostic, never proof that the
    /// claim settled or authority to retry it. Empty/partial bytes veto a
    /// second manual operation; unsafe evidence is reported as an error.
    pub(crate) fn has_recovery_claim(&self) -> Result<bool, String> {
        Ok(read_checkpoint(
            &self
                .checkpoint_path
                .with_file_name(recovery_name(&self.checkpoint_hash)),
        )?
        .is_some())
    }

    fn bind_manual_census(&self) -> Result<(), String> {
        let (census, fallback_pages) = self.census.historical_recovery_census(&self.source)?;
        census.validate_floor_identity(&self.source, &fallback_pages)?;
        persist_bound_capture(
            &self.checkpoint_path,
            &CapturedCensus {
                producer: self.producer.clone(),
                source: self.source.clone(),
                checkpoint_hash: Some(self.checkpoint_hash.clone()),
                census: self.census.clone(),
                windows: self.windows.clone(),
            },
        )
    }

    pub(crate) fn authorize_manual(
        self,
        selected_hash: &str,
        yes: bool,
        state: &Path,
        job: &str,
        target: &Path,
        worker: &File,
        guard: &UiUpdateGuard,
        handoff: &LeaseHandoff,
        windows: &[String],
    ) -> Result<Receipt, String> {
        if !yes || selected_hash != self.checkpoint_hash {
            return Err("Recovery requires --yes and the exact retained checkpoint SHA256; nothing was started".into());
        }
        if !valid_recovery_windows(windows)
            || self.windows.iter().any(|slot| !windows.contains(slot))
        {
            return Err("Recovery requires the original saved window slots".into());
        }
        if !self.original_census_complete {
            return Err("Recovery needs the complete original census. Repeat this exact command with --census PATH naming the retained pre-update installer census; the checkpoint was preserved".into());
        }
        if uuid::Uuid::parse_str(job).is_err() {
            return Err("Invalid explicit recovery job".into());
        }
        if self.has_recovery_claim()? {
            return Err("This checkpoint already has a recovery claim. Keep its evidence and inspect the serving background service; a partial claim cannot be retried or overwritten".into());
        }
        let bytes =
            read_checkpoint(&self.checkpoint_path)?.ok_or("Recovery checkpoint disappeared")?;
        self.validate(&bytes)?;
        self.bind_manual_census()?;
        let target = fs::canonicalize(target).map_err(|e| e.to_string())?;
        let layout = crate::update::locate(&target).map_err(|e| e.to_string())?;
        let cli =
            fs::canonicalize(crate::process::current_executable().map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        if crate::update::locate(&cli)
            .map_err(|e| e.to_string())?
            .version_root
            != layout.version_root
            || target != layout.version_root.join("bin/cagentsd")
        {
            return Err(
                "Explicit recovery requires the selected candidate's matched background service"
                    .into(),
            );
        }
        let worker = worker.try_clone().map_err(|e| e.to_string())?;
        let worker_path = state.join("lock");
        validate_lock(&worker, &worker_path).map_err(|e| e.to_string())?;
        let (fence, legacy) = guard.duplicate_for_recovery().map_err(|e| e.to_string())?;
        let fence_path = descriptor_path(&fence).map_err(|e| e.to_string())?;
        let legacy_path = descriptor_path(&legacy).map_err(|e| e.to_string())?;
        validate_lock(&fence, &fence_path).map_err(|e| e.to_string())?;
        validate_lock_mode(&legacy, &legacy_path, "READ").map_err(|e| e.to_string())?;
        let daemon = handoff
            .duplicate_for_recovery()
            .map_err(|e| e.to_string())?;
        let daemon_path = descriptor_path(&daemon).map_err(|e| e.to_string())?;
        validate_lock(&daemon, &daemon_path).map_err(|e| e.to_string())?;
        let paths = crate::daemon::RuntimePaths::discover().map_err(|e| e.to_string())?;
        if !same_authority_path(&daemon_path, &paths.lock)
            || crate::descriptor::connect_settled(&paths.socket).is_ok()
        {
            return Err(
                "Another background service is serving or starting; explicit recovery did not replace it"
                    .into(),
            );
        }
        let target_hash = executable_hash(&target)?;
        let mut request = ManualRequest {
            version: 1,
            job: job.into(),
            checkpoint: self.checkpoint_hash.clone(),
            source: self.source.clone(),
            target: target.clone(),
            target_hash: target_hash.clone(),
            census_hash: self.census.hash().map_err(|e| e.to_string())?,
            windows: windows.to_vec(),
        };
        let carried = request.carried_windows(state)?;
        request.windows.extend(carried);
        if !valid_recovery_windows(&request.windows) {
            return Err("The retained recovery window scope exceeds its limit".into());
        }
        let windows = request.windows.clone();
        let request = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(state.join(format!("{job}.request")))
            .map_err(|e| e.to_string())?;
        file.write_all(&request)
            .and_then(|_| file.sync_all())
            .map_err(|e| e.to_string())?;
        File::open(state)
            .and_then(|directory| directory.sync_all())
            .map_err(|e| e.to_string())?;
        let bytes =
            read_checkpoint(&self.checkpoint_path)?.ok_or("Recovery checkpoint disappeared")?;
        self.validate(&bytes)?;
        let mut authority = self.authority();
        authority.windows = windows;
        authority.job = job.into();
        authority.request_identity = digest(&request);
        authority.job_request_hash = digest(&request);
        authority.worker_path = worker_path;
        authority.fence_path = fence_path;
        authority.legacy_path = legacy_path;
        authority.daemon_path = daemon_path;
        authority.target = target;
        authority.target_hash = target_hash;
        validate_request_origin(&authority, &request)?;
        preflight_preparation_size(&authority, Some(&bytes))?;
        Ok(Receipt {
            #[cfg(target_os = "linux")]
            receipt: sealed_receipt(&authority).map_err(|e| e.to_string())?,
            #[cfg(target_os = "macos")]
            checkpoint: StandbyCheckpoint::Prepared,
            worker,
            fence,
            legacy,
            daemon: Some(daemon),
            authority,
        })
    }
}

impl Preparation {
    /// The caller obtains the census and sends prepare on the authenticated
    /// exact source connection. A preexisting checkpoint has no causal link to
    /// this job, even when its proof happens to name that same source. Refuse
    /// before prepare: old sources would overwrite same-source Prepared bytes.
    pub(crate) fn begin(
        state: &Path,
        job: &str,
        daemon: &DaemonImpact,
        census: Census,
        guard: &UiUpdateGuard,
    ) -> Result<Self, String> {
        let preparation = Self::assemble(state, job, daemon, census, guard)?;
        // Retain the original pages before shutdown. This file is evidence for
        // an explicitly authorized retry, never an automatic prepare receipt.
        persist_capture(
            &preparation.authority.checkpoint_path,
            &preparation.capture(),
        )?;
        Ok(preparation)
    }

    fn capture(&self) -> CapturedCensus {
        CapturedCensus {
            producer: Some(CaptureProducer::Proposed {
                job: self.authority.job.clone(),
                request_hash: self.authority.job_request_hash.clone(),
            }),
            source: self.authority.source.clone(),
            checkpoint_hash: None,
            census: self.authority.census.clone(),
            windows: self.authority.windows.clone(),
        }
    }

    /// Whatever [`Self::begin`] would refuse, refused before the update
    /// interrupts anything. It writes no capture; as `begin` would, it
    /// completes a checkpoint archival an interrupted helper left unfinished.
    pub(crate) fn preflight(
        state: &Path,
        job: &str,
        daemon: &DaemonImpact,
        census: Census,
        guard: &UiUpdateGuard,
    ) -> Result<(), String> {
        let preparation = Self::assemble(state, job, daemon, census, guard)?;
        capture_bytes(
            &preparation.authority.checkpoint_path,
            &preparation.capture(),
        )
        .map(drop)
    }

    fn assemble(
        state: &Path,
        job: &str,
        daemon: &DaemonImpact,
        census: Census,
        guard: &UiUpdateGuard,
    ) -> Result<Self, String> {
        let store = super::handoff::Store::discover()?;
        require_absent_checkpoint(&store.path)?;
        census.validate_capture(&daemon.capability.proof)?;
        if uuid::Uuid::parse_str(job).is_err() || !daemon.capability.proof.is_complete() {
            return Err("The update preparation has no complete job or source identity".into());
        }
        let worker = clone_descriptor(ORIGINAL_WORKER_FD).map_err(|e| e.to_string())?;
        let worker_path = state.join("lock");
        validate_lock(&worker, &worker_path).map_err(|e| e.to_string())?;
        let (fence, legacy) = guard.duplicate_for_recovery().map_err(|e| e.to_string())?;
        let fence_path = descriptor_path(&fence).map_err(|e| e.to_string())?;
        validate_lock(&fence, &fence_path).map_err(|e| e.to_string())?;
        let legacy_path = descriptor_path(&legacy).map_err(|e| e.to_string())?;
        validate_lock_mode(&legacy, &legacy_path, "READ").map_err(|e| e.to_string())?;
        let request_identity = digest(&serde_json::to_vec(daemon).map_err(|e| e.to_string())?);
        let job_request_hash = digest(
            &read_checkpoint(&state.join(format!("{job}.request")))?
                .ok_or("The update's exact request is unavailable")?,
        );
        let preparation = Self {
            authority: Authority {
                version: 1,
                origin: Origin::AcknowledgedPrepare,
                job: job.into(),
                request_identity,
                job_request_hash,
                reviewed: Some(daemon.clone()),
                source: daemon.capability.proof.clone(),
                census: census.into(),
                windows: guard.prepared_window_slots().to_vec(),
                expected: checkpointed_owners(daemon),
                checkpoint_path: store.path,
                checkpoint_hash: String::new(),
                worker_path,
                fence_path,
                legacy_path,
                daemon_path: PathBuf::new(),
                target: PathBuf::new(),
                target_hash: String::new(),
            },
            worker,
            fence,
            legacy,
        };
        preflight_preparation_size(&preparation.authority, None)?;
        Ok(preparation)
    }

    /// Call only after the exact peer acknowledges PrepareConfirmedUpgrade.
    /// A connection loss or an unacknowledged request cannot mint this receipt.
    pub(crate) fn acknowledged(self) -> Result<CapturedPreparation, String> {
        let result = self.capture_acknowledged();
        if let Err(error) = &result {
            eprintln!(
                "The source accepted preparation, but its recovery checkpoint could not be captured: {error}"
            );
        }
        result
    }

    fn capture_acknowledged(mut self) -> Result<CapturedPreparation, String> {
        self.validate_continuity()?;
        let bytes = read_checkpoint(&self.authority.checkpoint_path)?
            .ok_or("The acknowledged preparation has no checkpoint")?;
        validate_checkpoint(&self.authority, &bytes)?;
        let request_path = self
            .authority
            .worker_path
            .parent()
            .ok_or("Original worker has no state directory")?
            .join(format!("{}.request", self.authority.job));
        let request =
            read_checkpoint(&request_path)?.ok_or("The acknowledged update request disappeared")?;
        if digest(&request) != self.authority.job_request_hash {
            return Err(
                "The original update request changed before acknowledged checkpoint binding".into(),
            );
        }
        self.bind_acknowledged_checkpoint(&bytes)?;
        Ok(CapturedPreparation(self))
    }

    fn bind_acknowledged_checkpoint(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.authority.checkpoint_hash = digest(bytes);
        persist_bound_capture(
            &self.authority.checkpoint_path,
            &CapturedCensus {
                producer: Some(CaptureProducer::Acknowledged {
                    job: self.authority.job.clone(),
                    request_hash: self.authority.job_request_hash.clone(),
                }),
                source: self.authority.source.clone(),
                checkpoint_hash: Some(self.authority.checkpoint_hash.clone()),
                census: self.authority.census.clone(),
                windows: self.authority.windows.clone(),
            },
        )
    }

    fn validate_continuity(&self) -> Result<(), String> {
        validate_lock(&self.worker, &self.authority.worker_path).map_err(|e| e.to_string())?;
        validate_lock(&self.fence, &self.authority.fence_path).map_err(|e| e.to_string())?;
        validate_lock_mode(&self.legacy, &self.authority.legacy_path, "READ")
            .map_err(|e| e.to_string())
    }
}

impl CapturedPreparation {
    /// The source has exited and the caller holds its daemon lease handoff.
    /// A Ready checkpoint follows normal restoration; only byte-identical
    /// Prepared evidence can use the adoption-only recovery entry.
    pub(crate) fn receipt(
        self,
        target_daemon: &Path,
        handoff: &LeaseHandoff,
    ) -> Result<Option<Receipt>, String> {
        let result = self.make_receipt(target_daemon, None, handoff, false);
        if let Err(error) = &result {
            eprintln!(
                "The acknowledged preparation could not authorize successor recovery: {error}"
            );
        }
        result
    }

    /// A release archive already verified by the updater can name the daemon
    /// bytes before the installer creates their final absolute path.
    pub(crate) fn receipt_with_digest(
        self,
        target_daemon: &Path,
        verified_daemon_sha256: &str,
        handoff: &LeaseHandoff,
    ) -> Result<Option<Receipt>, String> {
        let result = self.make_receipt(target_daemon, Some(verified_daemon_sha256), handoff, false);
        if let Err(error) = &result {
            eprintln!(
                "The acknowledged preparation could not authorize successor recovery: {error}"
            );
        }
        result
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn standby_receipt(
        self,
        target_daemon: &Path,
        handoff: &LeaseHandoff,
    ) -> Result<Receipt, String> {
        self.make_receipt(target_daemon, None, handoff, true)?
            .ok_or_else(|| {
                "The acknowledged checkpoint did not authorize standby activation".to_owned()
            })
    }

    fn make_receipt(
        self,
        target_daemon: &Path,
        verified_digest: Option<&str>,
        handoff: &LeaseHandoff,
        transfer_ready: bool,
    ) -> Result<Option<Receipt>, String> {
        let mut preparation = self.0;
        preparation.validate_continuity()?;
        let input = open_checkpoint(&preparation.authority.checkpoint_path)?
            .ok_or("The acknowledged checkpoint disappeared before recovery")?;
        let bytes = read_checkpoint_input(&input)?;
        let phase = validate_checkpoint(&preparation.authority, &bytes)?;
        if phase == Phase::Ready {
            // The same acknowledged source may finish Prepared -> Ready while
            // this worker continuously owns its fences. Retain the full
            // original scope for the exact final bytes consumed by normal
            // restoration, including panes ended before that checkpoint.
            preparation.bind_acknowledged_checkpoint(&bytes)?;
            if !transfer_ready {
                return Ok(None);
            }
        }
        if digest(&bytes) != preparation.authority.checkpoint_hash {
            return Err("The Prepared checkpoint changed after this update acknowledged it; automatic recovery was refused".into());
        }
        if !target_daemon.is_absolute()
            || target_daemon
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(
                "Recovery needs the verified background service's absolute installation path"
                    .into(),
            );
        }
        preparation.authority.target = target_daemon.to_owned();
        preparation.authority.target_hash = match verified_digest {
            Some(hash)
                if hash.len() == 64
                    && hash
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) =>
            {
                hash.into()
            }
            Some(_) => return Err("Recovery background service digest is invalid".into()),
            None => executable_hash(target_daemon)?,
        };
        let daemon = handoff
            .duplicate_for_recovery()
            .map_err(|e| e.to_string())?;
        preparation.authority.daemon_path = descriptor_path(&daemon).map_err(|e| e.to_string())?;
        validate_lock(&daemon, &preparation.authority.daemon_path).map_err(|e| e.to_string())?;
        Ok(Some(Receipt {
            #[cfg(target_os = "linux")]
            receipt: sealed_receipt(&preparation.authority).map_err(|e| e.to_string())?,
            #[cfg(target_os = "macos")]
            checkpoint: if phase == Phase::Ready {
                StandbyCheckpoint::Ready(input)
            } else {
                StandbyCheckpoint::Prepared
            },
            worker: preparation.worker,
            fence: preparation.fence,
            legacy: preparation.legacy,
            daemon: Some(daemon),
            authority: preparation.authority,
        }))
    }
}

#[cfg(target_os = "macos")]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadyPlanEvidence<'a> {
    authority: std::borrow::Cow<'a, Authority>,
    checkpoint: (u64, u64),
    capture_digest: String,
}

#[cfg(target_os = "macos")]
impl ReadyPlanEvidence<'_> {
    pub(crate) fn same_boot(&self) -> io::Result<bool> {
        Ok(self.authority.source.boot_id == crate::daemon::read_boot_id()?)
    }

    pub(crate) fn names_current_runtime(&self) -> Result<bool, String> {
        let paths = crate::daemon::RuntimePaths::discover().map_err(|error| error.to_string())?;
        Ok(same_authority_path(
            &self.authority.daemon_path,
            &paths.lock,
        ))
    }

    pub(crate) fn names_job(&self, state: &Path, job: &str) -> bool {
        self.authority.job == job && self.authority.worker_path == state.join("lock")
    }

    #[cfg(feature = "host")]
    pub(crate) fn same_authority(&self, authority: &Authority) -> bool {
        self.authority.same_evidence(authority)
    }

    pub(crate) fn claim_exists(&self) -> Result<bool, String> {
        ready_evidence_exists(&self.authority, "claim")
    }

    pub(crate) fn source(&self) -> &HostSessionProof {
        &self.authority.source
    }

    pub(crate) fn saved_windows(&self) -> &[String] {
        &self.authority.windows
    }

    pub(crate) fn require_unclaimed_return(&self) -> Result<(), String> {
        if self.claim_exists()? {
            return Err("A Ready successor already claimed this update".into());
        }
        require_no_ready_effects_or_retry(&self.authority)
    }

    /// Keep the original saved work eligible for the selected source when the
    /// candidate disappeared before obtaining permission to touch it.
    pub(crate) fn verify_unclaimed_source(
        &self,
        worker: &File,
        guard: &UiUpdateGuard,
        handoff: &LeaseHandoff,
    ) -> Result<(), String> {
        let authority = &self.authority;
        if authority.version != 1
            || !matches!(authority.origin, Origin::AcknowledgedPrepare)
            || !self.same_boot().map_err(|error| error.to_string())?
            || !self.names_current_runtime()?
        {
            return Err("The selected source no longer owns the untouched Ready checkpoint".into());
        }
        let (fence, legacy) = guard
            .duplicate_for_recovery()
            .map_err(|error| error.to_string())?;
        let daemon = handoff
            .duplicate_for_recovery()
            .map_err(|error| error.to_string())?;
        for (file, path) in [
            (worker, &authority.worker_path),
            (&fence, &authority.fence_path),
            (&daemon, &authority.daemon_path),
        ] {
            validate_lock(file, path).map_err(|error| error.to_string())?;
        }
        validate_lock_mode(&legacy, &authority.legacy_path, "READ")
            .map_err(|error| error.to_string())?;
        self.require_unclaimed_return()?;
        ready_state_predecessor(authority, &daemon, None)?;
        validate_received_checkpoint(authority, Phase::Ready)?;
        self.exact_checkpoint()?;
        if validate_acknowledged_capture(authority)?.as_deref() != Some(&self.capture_digest) {
            return Err("The original Ready inventory changed".into());
        }
        let state = authority
            .worker_path
            .parent()
            .ok_or("The update directory disappeared")?;
        let request = read_checkpoint(&state.join(format!("{}.request", authority.job)))?
            .ok_or("Recovery update request disappeared")?;
        if digest(&request) != authority.job_request_hash {
            return Err("The recovery update request changed after preparation".into());
        }
        validate_request_origin(authority, &request)?;
        Ok(())
    }

    /// A held source return is eligible only after both staged attempts
    /// positively exited without changing the workspace.
    pub(crate) fn held_return_predecessor(
        &self,
        original: &crate::daemon::holder_registry::Process,
        daemon: &File,
    ) -> Result<ReadyStatePredecessor, String> {
        let authority = &self.authority;
        if authority.version != 1
            || !matches!(authority.origin, Origin::AcknowledgedPrepare)
            || !self.same_boot().map_err(|error| error.to_string())?
            || !self.names_current_runtime()?
        {
            return Err("The owned Ready checkpoint belongs to another update".into());
        }
        let (first, fingerprint) = self.first_claim()?;
        let (retry, _) = self.read_claim("retry-claim")?;
        let first_proof = first
            .successor_proof
            .as_ref()
            .ok_or("Missing first claimant proof")?;
        let retry_proof = retry
            .successor_proof
            .as_ref()
            .ok_or("Missing retry claimant proof")?;
        if original.pid <= 1
            || original.start == 0
            || retry.retry_of.as_deref() != Some(fingerprint.as_str())
            || first.successor == retry.successor
            || original == &first.successor
            || original == &retry.successor
            || first_proof.host_session_id == retry_proof.host_session_id
            || first_proof.host_session_id == authority.source.host_session_id
            || retry_proof.host_session_id == authority.source.host_session_id
            || !first.exited()?
            || !retry.exited()?
            || !crate::pinned_process::exited_since(original.pid as u32, original.start)
                .map_err(|error| error.to_string())?
        {
            return Err(
                "The installed update did not prove both untouched successors exited".into(),
            );
        }
        for stage in [
            "effects",
            "retry-effects",
            "init-start",
            "init-complete",
            "retry-init-start",
            "retry-init-complete",
            "restore",
            "return-claim",
            "return-effects",
        ] {
            if ready_evidence_exists(authority, stage)? {
                return Err("The installed successor began changing saved work".into());
            }
        }
        validate_lock(daemon, &authority.daemon_path).map_err(|error| error.to_string())?;
        validate_received_checkpoint(authority, Phase::Ready)?;
        self.exact_checkpoint()?;
        if validate_acknowledged_capture(authority)?.as_deref() != Some(&self.capture_digest) {
            return Err("The original Ready inventory changed".into());
        }
        let state = authority
            .worker_path
            .parent()
            .ok_or("Missing held update directory")?;
        let request = read_checkpoint(&state.join(format!("{}.request", authority.job)))?
            .ok_or("Missing held update request")?;
        if digest(&request) != authority.job_request_hash {
            return Err("The held update request changed".into());
        }
        validate_request_origin(authority, &request)?;
        let (runtime, runtime_pid) = crate::daemon::lease_handoff::recorded_owner(daemon)
            .map_err(|error| error.to_string())?;
        select_held_return_predecessor(
            [
                (&authority.source, original.pid as u32),
                (first_proof, first.successor.pid as u32),
                (retry_proof, retry.successor.pid as u32),
            ],
            &runtime,
            runtime_pid,
            |proof| {
                crate::instance::state_claim::last_daemon_pid(&authority.daemon_path, proof)
                    .map_err(|error| error.to_string())
            },
        )
    }

    #[cfg(feature = "host")]
    pub(crate) fn accept_held_return(
        self,
        original: &crate::daemon::holder_registry::Process,
        [worker, fence, legacy]: [File; STANDBY_RECEIPT_DESCRIPTORS],
        daemon: File,
    ) -> Result<ReadyAdmission, String> {
        let authority = self.authority.as_ref();
        for (file, path) in [
            (&worker, &authority.worker_path),
            (&fence, &authority.fence_path),
            (&daemon, &authority.daemon_path),
        ] {
            validate_lock(file, path).map_err(|error| error.to_string())?;
        }
        validate_lock_mode(&legacy, &authority.legacy_path, "READ")
            .map_err(|error| error.to_string())?;
        let saved_predecessor = self.held_return_predecessor(original, &daemon)?;
        let successor =
            crate::daemon::new_host_session_proof().map_err(|error| error.to_string())?;
        let process = crate::daemon::holder_registry::Process::read(std::process::id() as i32)
            .map_err(|error| error.to_string())?;
        record_held_return_actor(
            authority,
            &self.capture_digest,
            "return-claim",
            &successor,
            process,
        )?;
        Ok(ReadyAdmission {
            authority: self.authority.into_owned(),
            custody: Inherited {
                authority: None,
                worker,
                fence,
                legacy,
                daemon,
            },
            successor,
            saved_predecessor,
            runtime_claim: None,
            requires_durable_workspace: true,
            retry_predecessor: None,
            return_capture: Some(self.capture_digest),
        })
    }

    pub(crate) fn verified_held_return_owner(
        &self,
    ) -> Result<Option<(HostSessionProof, crate::daemon::holder_registry::Process)>, String> {
        if !ready_evidence_exists(&self.authority, "return-ready")? {
            return Ok(None);
        }
        let (claim, claimed) = self.read_claim("return-claim")?;
        let (_, ready) = self.read_claim("return-ready")?;
        if claimed != ready || claim.retry_of.is_some() {
            return Err("A different process recorded the held return result".into());
        }
        let proof = claim
            .successor_proof
            .ok_or("The held return has no exact successor proof")?;
        Ok(Some((proof, claim.successor)))
    }

    pub(crate) fn claimed_process_exited(&self) -> Result<bool, String> {
        self.latest_claim()?.exited()
    }

    fn latest_claim(&self) -> Result<ReadyClaim, String> {
        let (first, first_digest) = self.first_claim()?;
        if ready_evidence_exists(&self.authority, "retry-claim")? {
            let (retry, _) = self.read_claim("retry-claim")?;
            if retry.retry_of.as_deref() != Some(first_digest.as_str())
                || retry.successor_proof.is_none()
                || !first.exited()?
            {
                return Err("The installed update has no exact retry claimant to settle".into());
            }
            return Ok(retry);
        }
        Ok(first)
    }

    pub(crate) fn verify_exited_cutover_claim(
        &self,
        request: &str,
        checkpoint: &str,
        source: &HostSessionProof,
        windows: &[String],
        successor: &HostSessionProof,
        process: &crate::daemon::holder_registry::Process,
    ) -> Result<(), String> {
        let claim = self.latest_claim()?;
        if claim.request_digest != request
            || claim.checkpoint_digest != checkpoint
            || &claim.source != source
            || self.saved_windows() != windows
            || claim.successor_proof.as_ref() != Some(successor)
            || &claim.successor != process
            || !claim.exited()?
        {
            return Err(
                "The installed cutover does not name the exact exited Ready claimant".into(),
            );
        }
        Ok(())
    }

    pub(crate) fn matches_cutover_inventory(
        &self,
        terminals: &[crate::model::TerminalSession],
        chats: &[crate::chat::Session],
    ) -> bool {
        self.authority.census.terminals == terminals && self.authority.census.chats == chats
    }

    /// The completed claimant published both owner records before it could
    /// restore any work. Both must still name that exact exited process.
    pub(crate) fn verify_completed_runtime_owner(
        &self,
        handoff: &LeaseHandoff,
        successor: &HostSessionProof,
        process: &crate::daemon::holder_registry::Process,
    ) -> Result<(), String> {
        let daemon = handoff
            .duplicate_for_recovery()
            .map_err(|error| error.to_string())?;
        validate_lock(&daemon, &self.authority.daemon_path).map_err(|error| error.to_string())?;
        let (runtime, pid) = crate::daemon::lease_handoff::recorded_owner(&daemon)
            .map_err(|error| error.to_string())?;
        let saved =
            crate::instance::state_claim::last_daemon_pid(&self.authority.daemon_path, successor)
                .map_err(|error| error.to_string())?;
        if &runtime != successor || process.pid as u32 != pid || saved != Some(pid) {
            return Err("The restored claimant no longer owns the saved workspace".into());
        }
        Ok(())
    }

    pub(crate) fn require_pre_effects_retry(&self) -> Result<(), String> {
        self.retry_predecessor().map(drop)
    }

    fn read_claim(&self, name: &str) -> Result<(ReadyClaim, String), String> {
        let authority = &self.authority;
        let bytes = read_checkpoint(&ready_evidence_path(authority, name)?)?
            .ok_or("The update's Ready claim is missing")?;
        let claim: ReadyClaim =
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        if claim.version != 1
            || claim.job != authority.job
            || claim.request_digest != authority.job_request_hash
            || claim.reviewed_digest != authority.request_identity
            || claim.checkpoint_digest != authority.checkpoint_hash
            || claim.capture_digest != self.capture_digest
            || claim.source != authority.source
            || claim.target != authority.target
            || claim.target_digest != authority.target_hash
            || claim.successor.pid <= 1
            || claim.successor.start == 0
            || claim.successor_proof.as_ref().is_some_and(|proof| {
                !proof.is_complete()
                    || proof == &claim.source
                    || proof.boot_id != claim.source.boot_id
            })
            || !self.same_boot().map_err(|error| error.to_string())?
        {
            return Err("The installed update has no exact claimant to settle".into());
        }
        Ok((claim, digest(&bytes)))
    }

    fn first_claim(&self) -> Result<(ReadyClaim, String), String> {
        let (claim, fingerprint) = self.read_claim("claim")?;
        if claim.retry_of.is_some() {
            return Err("The original Ready claim names an unexpected predecessor".into());
        }
        Ok((claim, fingerprint))
    }

    fn retry_predecessor(&self) -> Result<(ReadyClaim, String), String> {
        let (claim, fingerprint) = self.first_claim()?;
        const LIVE: &str =
            "The update's first successor could not be confirmed stopped before workspace changes";
        let claimant = claim.successor_proof.as_ref().ok_or(LIVE)?;
        if !claim.exited()? {
            return Err(LIVE.into());
        }
        // Observe the boundary after exit so the first claimant cannot
        // start restoring between this read and the process check.
        verify_ready_workspace_retry(&self.authority, claimant)?;
        Ok((claim, fingerprint))
    }

    #[cfg(feature = "host")]
    pub(crate) fn verify_unmodified_checkpoint(&self) -> Result<(), String> {
        self.exact_checkpoint().map(drop)
    }

    #[cfg(feature = "host")]
    pub(crate) fn verify_parked_workspace_initialization(&self) -> Result<(), String> {
        const UNPROVED: &str = "The installed update has no exact claimant proof";
        let (first, _) = self.first_claim()?;
        let latest = self.latest_claim()?;
        // Observe the receipts after the exit, so none can still appear.
        if !latest.exited()? {
            return Err("The installed update's claimant is still running".into());
        }
        let retry = match &latest.retry_of {
            Some(_) => Some(latest.successor_proof.as_ref().ok_or(UNPROVED)?),
            None => None,
        };
        let first = first.successor_proof.as_ref().ok_or(UNPROVED)?;
        verify_selected_initialization(&self.authority, first, retry)
    }

    fn exact_checkpoint(&self) -> Result<File, String> {
        let original = open_checkpoint(&self.authority.checkpoint_path)?
            .ok_or("The approved Ready checkpoint disappeared")?;
        let metadata = original.metadata().map_err(|error| error.to_string())?;
        if (metadata.dev(), metadata.ino()) != self.checkpoint {
            return Err("The original Ready checkpoint was replaced".into());
        }
        if digest(&read_checkpoint_input(&original)?) != self.authority.checkpoint_hash {
            return Err("The original Ready checkpoint changed".into());
        }
        Ok(original)
    }

    /// Rebind an untouched approval to the newly held locks. No generic
    /// Ready checkpoint can grant this authority after coordinator loss.
    pub(crate) fn reopen(
        self,
        target: &Path,
        worker: &File,
        guard: &UiUpdateGuard,
        handoff: &LeaseHandoff,
        reserved: bool,
    ) -> Result<Receipt, String> {
        let authority = self.authority.as_ref();
        validate_host_context(authority)?;
        if authority.version != 1
            || !matches!(authority.origin, Origin::AcknowledgedPrepare)
            || authority.source.boot_id
                != crate::daemon::read_boot_id().map_err(|error| error.to_string())?
        {
            return Err("The Ready plan does not belong to this boot's acknowledged update".into());
        }
        validate_authority_target(target, authority).map_err(|error| error.to_string())?;
        validate_received_checkpoint(authority, Phase::Ready)?;
        if validate_acknowledged_capture(authority)?.as_deref() != Some(&self.capture_digest) {
            return Err("The original Ready inventory capture changed".into());
        }

        let (fence, legacy) = guard
            .duplicate_for_recovery()
            .map_err(|error| error.to_string())?;
        let daemon = handoff
            .duplicate_for_recovery()
            .map_err(|error| error.to_string())?;
        for (file, path) in [
            (worker, &authority.worker_path),
            (&fence, &authority.fence_path),
            (&daemon, &authority.daemon_path),
        ] {
            validate_lock(file, path).map_err(|error| error.to_string())?;
        }
        validate_lock_mode(&legacy, &authority.legacy_path, "READ")
            .map_err(|error| error.to_string())?;
        let prior = if self.claim_exists()? {
            if !reserved {
                return Err("An earlier Ready claimant has no shared update reservation".into());
            }
            Some(self.retry_predecessor()?.0)
        } else {
            require_no_ready_effects_or_retry(authority)?;
            None
        };
        ready_state_predecessor(authority, &daemon, prior.as_ref())?;
        let original = self.exact_checkpoint()?;
        Ok(Receipt {
            checkpoint: StandbyCheckpoint::Ready(original),
            worker: worker.try_clone().map_err(|error| error.to_string())?,
            fence,
            legacy,
            daemon: Some(daemon),
            authority: self.authority.into_owned(),
        })
    }
}

impl Receipt {
    #[cfg(target_os = "macos")]
    pub(crate) fn is_ready(&self) -> bool {
        matches!(self.checkpoint, StandbyCheckpoint::Ready(_))
    }
    pub(crate) fn saved_windows(&self) -> &[String] {
        &self.authority.windows
    }

    pub(crate) fn release_daemon_reservation(&mut self) {
        self.daemon.take();
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn inherit(&self, command: &mut Command) -> io::Result<()> {
        forward(command, self.files()?)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn inherit(&self, _command: &mut Command) -> io::Result<()> {
        Err(io::Error::other(
            "Darwin Prepared recovery requires the private standby channel",
        ))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn files(&self) -> io::Result<[&File; 5]> {
        Ok([
            &self.receipt,
            &self.worker,
            &self.fence,
            self.daemon.as_ref().ok_or_else(|| {
                io::Error::other("Recovery background service reservation was already released")
            })?,
            &self.legacy,
        ])
    }

    /// The original, exact Ready bytes still precede any provider restore.
    /// A changed phase or even a byte change removes the retry authority.
    #[cfg(target_os = "macos")]
    pub(crate) fn ready_before_restore(&self) -> Result<bool, String> {
        let StandbyCheckpoint::Ready(original) = &self.checkpoint else {
            return Ok(false);
        };
        // The successor can open or migrate the saved store before changing
        // Ready to Restoring. Untouched checkpoint bytes alone cannot prove
        // that no successor started using the store.
        if ready_evidence_exists(&self.authority, "claim")?
            || ready_evidence_exists(&self.authority, "effects")?
            || ready_evidence_exists(&self.authority, "retry-claim")?
        {
            return Ok(false);
        }
        let Some(current) = open_checkpoint(&self.authority.checkpoint_path)? else {
            return Ok(false);
        };
        let original = original.metadata().map_err(|error| error.to_string())?;
        let current_metadata = current.metadata().map_err(|error| error.to_string())?;
        // A failed restore can write byte-identical Ready contents again.
        // It does so by atomic replacement, so those bytes are a different
        // file and cannot authorize an automatic replay from this worker.
        Ok(
            (original.dev(), original.ino()) == (current_metadata.dev(), current_metadata.ino())
                && digest(&read_checkpoint_input(&current)?) == self.authority.checkpoint_hash,
        )
    }

    /// Evidence from the original open checkpoint, before any standby receives
    /// permission to use the saved store.
    #[cfg(target_os = "macos")]
    pub(crate) fn ready_plan_evidence(&self) -> Result<ReadyPlanEvidence<'_>, String> {
        if !self.ready_before_restore()? {
            return Err("The exact Ready checkpoint is no longer unclaimed".into());
        }
        self.acknowledged_ready_plan()
    }

    /// Only the original installed worker calls this after settling its child.
    /// It still holds the exact OFD offered to the claimant at activation.
    #[cfg(target_os = "macos")]
    pub(crate) fn can_retry_continuously(&self, exited_pid: u32) -> Result<bool, String> {
        if !ready_evidence_exists(&self.authority, "claim")? {
            return self.ready_before_restore();
        }
        let plan = self.acknowledged_ready_plan()?;
        let (prior, fingerprint) = plan.retry_predecessor()?;
        if prior.successor.pid as u32 != exited_pid {
            return Err("The Ready claim belongs to a different standby".into());
        }
        plan.exact_checkpoint()?;
        let daemon = self
            .daemon
            .as_ref()
            .ok_or("The runtime lease was released")?;
        runtime_journal::finish_interrupted_write(&self.authority, &prior, &fingerprint, daemon)?;
        ready_state_predecessor(&self.authority, daemon, Some(&prior))?;
        Ok(true)
    }

    #[cfg(target_os = "macos")]
    fn acknowledged_ready_plan(&self) -> Result<ReadyPlanEvidence<'_>, String> {
        let StandbyCheckpoint::Ready(checkpoint) = &self.checkpoint else {
            return Err("Only an acknowledged Ready checkpoint can authorize this plan".into());
        };
        let metadata = checkpoint.metadata().map_err(|error| error.to_string())?;
        Ok(ReadyPlanEvidence {
            authority: std::borrow::Cow::Borrowed(&self.authority),
            checkpoint: (metadata.dev(), metadata.ino()),
            capture_digest: validate_acknowledged_capture(&self.authority)?
                .ok_or("The Ready checkpoint has no acknowledged preparation")?,
        })
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn standby_proof(
        &self,
        executable: &Path,
    ) -> io::Result<(&Authority, [&File; STANDBY_RECEIPT_DESCRIPTORS])> {
        validate_authority_target(executable, &self.authority)?;
        let daemon = self.daemon.as_ref().ok_or_else(|| {
            io::Error::other("Recovery background service reservation was already released")
        })?;
        validate_lock(daemon, &self.authority.daemon_path)?;
        encoded_size(&self.authority, STANDBY_RECEIPT_LIMIT).map_err(io::Error::other)?;
        Ok((&self.authority, [&self.worker, &self.fence, &self.legacy]))
    }

    /// Bind the target's verified serving proof to this exact Prepared job.
    /// The target's census verifier checks the live inventory on its own wire.
    pub(crate) fn verify_successor(
        &self,
        serving: &HostSessionProof,
    ) -> Result<RecoveryOutcome, String> {
        let record = read_verified_record_identity(
            &self.authority.checkpoint_path,
            &self.authority.checkpoint_hash,
            &self.authority.source,
            &self.authority.census,
            &self.authority.target,
            Some(&self.authority),
            Some(&self.authority.target_hash),
            serving,
        )?;
        Ok(RecoveryOutcome {
            paused_terminals: record.paused_terminals,
            paused_chats: record.paused_chats,
            adopted_chats: record.adopted_chats,
        })
    }
}

fn read_settled_checkpoint(
    checkpoint_path: &Path,
    checkpoint_hash: &str,
    outcome_hash: &str,
) -> Result<Vec<u8>, String> {
    if let Some(bytes) = read_checkpoint(checkpoint_path)? {
        if digest(&bytes) != checkpoint_hash {
            return Err("The canonical checkpoint differs from the settled outcome".into());
        }
        return Ok(bytes);
    }
    let (_, proof, _) = load_retirement(checkpoint_path, Some(checkpoint_hash))?
        .ok_or("The Prepared checkpoint and its verified retirement disappeared")?;
    if proof.outcome_sha256 != outcome_hash {
        return Err("Prepared retirement names a different original outcome".into());
    }
    let bytes =
        read_checkpoint(&proof.archive_path)?.ok_or("The verified Prepared archive disappeared")?;
    if digest(&bytes) != checkpoint_hash {
        return Err("The Prepared archive changed after retirement".into());
    }
    Ok(bytes)
}

/// Both the target's inventory verifier and the sealed receipt authenticate
/// the same durable outcome. Only the sealed receipt has the original authority.
fn read_verified_record_identity(
    checkpoint_path: &Path,
    checkpoint_hash: &str,
    source: &HostSessionProof,
    census: &StoredCensus,
    target: &Path,
    request: Option<&Authority>,
    target_hash: Option<&str>,
    serving: &HostSessionProof,
) -> Result<RecoveryRecord, String> {
    let path = checkpoint_path.with_file_name(recovery_name(checkpoint_hash));
    let bytes =
        read_checkpoint(&path)?.ok_or("The recovery background service has no durable outcome")?;
    let record = decode_recovery_record(checkpoint_path, &bytes)?;
    let checkpoint = read_settled_checkpoint(checkpoint_path, checkpoint_hash, &digest(&bytes))?;
    validate_settled_record(&record, &checkpoint, checkpoint_path, target)?;
    if !record.settled
        || record.version != 2
        || request.is_some_and(|authority| {
            record.job != authority.job
                || record.request_identity != authority.request_identity
                || record.origin != authority.origin
                || record.job_request_hash != authority.job_request_hash
                || record.reviewed != authority.reviewed
                || record.windows != authority.windows
        })
        || &record.source != source
        || record.checkpoint_hash != checkpoint_hash
        || digest(&checkpoint) != checkpoint_hash
        || target_hash.is_some_and(|hash| record.target_hash != hash)
        || record.target.as_deref() != Some(target)
        || executable_hash(target)? != record.target_hash
        || !record
            .census
            .same_bytes(census)
            .map_err(|error| error.to_string())?
        || record.successor.as_ref() != Some(serving)
        || !serving.is_complete()
    {
        return Err(
            "The serving background service has not verified this exact recovery outcome".into(),
        );
    }
    let evidence = PendingRecovery {
        source: source.clone(),
        checkpoint_hash: checkpoint_hash.into(),
        census: census.clone(),
        windows: Vec::new(),
        original_census_complete: true,
        producer: None,
        checkpoint_path: checkpoint_path.to_owned(),
    };
    evidence.validate(&checkpoint)?;
    record.validate_census()?;
    Ok(record)
}

fn read_verified_record(
    checkpoint_path: &Path,
    checkpoint_hash: &str,
    source: &HostSessionProof,
    census: &StoredCensus,
    target: &Path,
    request: Option<&Authority>,
    target_hash: Option<&str>,
    serving: &HostSessionProof,
    live_terminals: &[crate::terminal_ipc::TerminalDescriptor],
    live_chats: &[Session],
) -> Result<RecoveryRecord, String> {
    let record = read_verified_record_identity(
        checkpoint_path,
        checkpoint_hash,
        source,
        census,
        target,
        request,
        target_hash,
        serving,
    )?;
    record.verify_live_inventory(serving, live_terminals, live_chats)?;
    Ok(record)
}

impl RecoveryRecord {
    /// A startup publisher uses the same lineage checks as an external
    /// installer, against the live owner's inventory before opening admission.
    pub fn verify_live_inventory(
        &self,
        serving: &HostSessionProof,
        live_terminals: &[crate::terminal_ipc::TerminalDescriptor],
        live_chats: &[Session],
    ) -> Result<(), String> {
        if !self.settled || self.successor.as_ref() != Some(serving) || !serving.is_complete() {
            return Err("The replacement has not settled this recovery".into());
        }
        let target = self
            .target
            .as_deref()
            .ok_or("Recovery is missing its exact target")?;
        let terminals: BTreeSet<_> = live_terminals.iter().map(|item| item.session.id).collect();
        let chats: BTreeSet<_> = live_chats.iter().map(|item| item.id).collect();
        if terminals.len() != live_terminals.len()
            || chats.len() != live_chats.len()
            || terminals != self.adopted_terminals.iter().copied().collect()
            || chats != self.adopted_chats.iter().copied().collect()
            || self.adopted_chat_descriptors.len() != live_chats.len()
            || self.adopted_terminal_descriptors.len() != live_terminals.len()
            || live_terminals.iter().any(|item| {
                !self
                    .adopted_terminal_descriptors
                    .iter()
                    .any(|issued| same_adopted_terminal(issued, item, serving))
                    || !verified_terminal(&self.census, item, serving, target)
            })
            || live_chats.iter().any(|item| {
                !self.adopted_chat_descriptors.contains(item)
                    || !verified_chat(&self.census, item, serving, live_terminals, target)
            })
        {
            return Err(
                "The serving recovery inventory differs from its verified original owners".into(),
            );
        }
        Ok(())
    }
}

fn same_adopted_terminal(
    issued: &crate::terminal_ipc::TerminalDescriptor,
    actual: &crate::terminal_ipc::TerminalDescriptor,
    serving: &HostSessionProof,
) -> bool {
    let mut before = issued.session.clone();
    let after = actual.session.clone();
    if before.continuity.live_proof().as_ref() != Some(serving)
        || after.continuity.live_proof().as_ref() != Some(serving)
    {
        return false;
    }
    // Attachment is per client; neither it nor output/activity advances a
    // terminal's issued allocation or authenticated ownership.
    before.continuity = after.continuity.clone();
    before == after
        && match (issued.lineage, actual.lineage) {
            (Some(expected), Some(observed)) => {
                observed == expected
                    && crate::terminal_ipc::TerminalLineage::from_history(
                        expected.token,
                        &issued.upgrade_sources,
                        &issued.upgrade_relaunches,
                    )
                    .is_ok_and(|contents| contents == expected)
            }
            (None, None) => {
                issued.upgrade_sources == actual.upgrade_sources
                    && issued.upgrade_relaunches == actual.upgrade_relaunches
            }
            _ => false,
        }
}

fn recovered_terminal(known: &TerminalSession, actual: &TerminalSession) -> bool {
    known.id == actual.id
        && known.launch == actual.launch
        && known.owned_codex_listener == actual.owned_codex_listener
        && known.recovery_origin == actual.recovery_origin
        && known.predecessor == actual.predecessor
}

fn verified_terminal(
    census: &Census,
    actual: &crate::terminal_ipc::TerminalDescriptor,
    serving: &HostSessionProof,
    target_daemon: &Path,
) -> bool {
    census
        .terminals
        .iter()
        .chain(
            census
                .chats
                .iter()
                .filter_map(|chat| chat.terminal.as_deref()),
        )
        .any(|known| {
            (recovered_terminal(known, &actual.session)
                || verified_console_terminal(census, known, actual, target_daemon))
                && actual
                    .upgrade_sources
                    .iter()
                    .any(|source| same_terminal(known, source))
                && match actual.session.continuity.live_proof() {
                    Some(proof) => proof == *serving,
                    None => matches!(
                        actual.session.continuity,
                        crate::model::TerminalContinuity::RelaunchAvailable { .. }
                    ),
                }
        })
}

fn verified_console_terminal(
    census: &Census,
    known: &TerminalSession,
    actual: &crate::terminal_ipc::TerminalDescriptor,
    target_daemon: &Path,
) -> bool {
    let paired = census.chats.iter().any(|chat| {
        chat.id == known.id
            && chat.launch.provider == crate::agent::Provider::Claude
            && chat.native_continuity.is_supported_retained_actor()
            && chat
                .terminal
                .as_ref()
                .is_some_and(|terminal| same_terminal(known, terminal))
    });
    if !paired
        || crate::agent_execution::console_agent(&known.launch).is_none()
        || Path::new(&actual.session.launch.program)
            != target_daemon.with_file_name(crate::companion::Product::Cli.file_name())
        || !actual.upgrade_relaunches.iter().any(|accepted| {
            same_terminal(known, &accepted.source) && accepted.recipe == actual.session.launch
        })
    {
        return false;
    }
    // The authenticated retained actor records the old view and its exact
    // replacement recipe. Only this installation's thin CLI may change.
    let mut normalized = actual.session.clone();
    normalized.launch.program.clone_from(&known.launch.program);
    recovered_terminal(known, &normalized)
}

fn verified_chat(
    census: &Census,
    actual: &Session,
    serving: &HostSessionProof,
    live_terminals: &[crate::terminal_ipc::TerminalDescriptor],
    target_daemon: &Path,
) -> bool {
    census.chats.iter().any(|known| {
        let mut normalized = actual.clone();
        if let (Some(before), Some(after)) = (&known.terminal, &mut normalized.terminal)
            && !recovered_terminal(before, after)
        {
            let verified_pair = live_terminals.iter().any(|terminal| {
                recovered_terminal(after, &terminal.session)
                    && verified_terminal(census, terminal, serving, target_daemon)
            });
            if !verified_pair {
                return false;
            }
            after.launch.program.clone_from(&before.launch.program);
        }
        recovered_chat(known, &normalized, serving)
    })
}

fn recovered_chat(known: &Session, actual: &Session, serving: &HostSessionProof) -> bool {
    recovered_chat_owner(known, actual, serving, true)
}

// Ordinary holder authentication may retain the same actor after /clear or a
// confirmed thread switch. That counts as a live original owner, but never as
// an alias for the original conversation's captured page.
fn current_recovered_chat(known: &Session, actual: &Session, serving: &HostSessionProof) -> bool {
    recovered_chat_owner(known, actual, serving, false)
}

fn captured_chat_alias(
    census: &Census,
    known: &Session,
    actual: &Session,
    serving: &HostSessionProof,
) -> bool {
    let captured = known.launch.session_id.as_ref().or_else(|| {
        census
            .snapshots
            .iter()
            .find(|saved| saved.source == *known)
            .and_then(|saved| saved.snapshot.session_id.as_ref())
    });
    captured == actual.launch.session_id.as_ref() && recovered_chat(known, actual, serving)
}

fn recovered_chat_owner(
    known: &Session,
    actual: &Session,
    serving: &HostSessionProof,
    exact_thread: bool,
) -> bool {
    known.id == actual.id
        && actual.proof.as_ref() == Some(serving)
        && known.launch.provider == actual.launch.provider
        && known.launch.recipe == actual.launch.recipe
        && (!exact_thread
            || known
                .launch
                .session_id
                .as_ref()
                .is_none_or(|id| actual.launch.session_id.as_ref() == Some(id)))
        && known.native_continuity == actual.native_continuity
        && actual.native_continuity.retains_provider()
        && known.owned_codex_listener == actual.owned_codex_listener
        && match (&known.terminal, &actual.terminal) {
            (None, None) => true,
            (Some(before), Some(after)) => {
                recovered_terminal(before, after)
                    && after.continuity.live_proof().as_ref() == Some(serving)
            }
            _ => false,
        }
}

/// A failed or ineligible recovery capture must still check Ready before any
/// ordinary successor starts. A matching proof alone never waives Prepared.
pub(crate) fn require_ready(daemon: &DaemonImpact, census: &Census) -> Result<(), String> {
    let authority = Authority {
        version: 1,
        origin: Origin::AcknowledgedPrepare,
        job: String::new(),
        request_identity: String::new(),
        job_request_hash: String::new(),
        reviewed: Some(daemon.clone()),
        source: daemon.capability.proof.clone(),
        census: census.clone().into(),
        windows: Vec::new(),
        expected: checkpointed_owners(daemon),
        checkpoint_path: PathBuf::new(),
        checkpoint_hash: String::new(),
        worker_path: PathBuf::new(),
        fence_path: PathBuf::new(),
        legacy_path: PathBuf::new(),
        daemon_path: PathBuf::new(),
        target: PathBuf::new(),
        target_hash: String::new(),
    };
    let bytes = super::handoff::Store::discover()?
        .read_bytes()?
        .ok_or("The acknowledged source has no Ready checkpoint")?;
    if validate_checkpoint(&authority, &bytes)? != Phase::Ready {
        return Err("The acknowledged preparation is still Prepared; previous provider shutdown is unconfirmed and ordinary startup is refused".into());
    }
    Ok(())
}

/// The reviewed owners the source's checkpoint must name. A conversation
/// whose provider already ended is reviewed, so the user sees it reopen, but
/// the source has nothing of it to checkpoint and leaves it out.
pub fn checkpointed_owners(reviewed: &DaemonImpact) -> Vec<(SessionKind, TerminalId)> {
    reviewed
        .sessions
        .iter()
        .filter(|item| item.checkpointed())
        .map(|item| (item.kind, item.id))
        .collect()
}

fn validate_checkpoint(authority: &Authority, bytes: &[u8]) -> Result<Phase, String> {
    let checkpoint: CheckpointIndex = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if !(1..=5).contains(&checkpoint.version)
        || checkpoint.proof != authority.source
        || !matches!(checkpoint.phase, Phase::Prepared | Phase::Ready)
    {
        return Err("The checkpoint is not this update's acknowledged source preparation".into());
    }
    let mut terminals = BTreeSet::new();
    for item in checkpoint.terminals.iter().chain(&checkpoint.carried) {
        let source = &item.source;
        if !terminals.insert(source.id)
            || source.continuity.live_proof().as_ref() != Some(&authority.source)
            || !authority
                .census
                .terminals
                .iter()
                .any(|known| same_terminal(known, source))
        {
            return Err(
                "The prepared terminal inventory does not match the acknowledged source census"
                    .into(),
            );
        }
    }
    let mut chats = BTreeSet::new();
    for item in &checkpoint.chats {
        let source = &item.source;
        if !chats.insert(source.id)
            || source.proof.as_ref() != Some(&authority.source)
            || !authority
                .census
                .chats
                .iter()
                .any(|known| same_chat(known, source, &item.launch))
        {
            return Err(
                "The prepared chat inventory does not match the acknowledged source census".into(),
            );
        }
    }
    if authority.expected.iter().any(|(kind, id)| match kind {
        SessionKind::Terminal => !terminals.contains(id),
        SessionKind::NativeChat => !chats.contains(id),
    }) {
        return Err("The acknowledged checkpoint omitted a reviewed source owner".into());
    }
    Ok(checkpoint.phase)
}

fn same_terminal(known: &TerminalSession, source: &TerminalSession) -> bool {
    known.id == source.id
        && known.launch == source.launch
        && known.continuity.live_proof() == source.continuity.live_proof()
        && known.owned_codex_listener == source.owned_codex_listener
        && known.recovery_origin == source.recovery_origin
        && known.predecessor == source.predecessor
}

fn same_chat(known: &Session, source: &Session, effective: &crate::chat::Launch) -> bool {
    known.id == source.id
        && known.proof == source.proof
        && known.launch.provider == source.launch.provider
        && known.launch.recipe == source.launch.recipe
        && known.owned_codex_listener == source.owned_codex_listener
        && match (&known.terminal, &source.terminal) {
            (None, None) => true,
            (Some(known), Some(source)) => same_terminal(known, source),
            _ => false,
        }
        // ChatList projects the provider's confirmed identity over the issued
        // descriptor. Frozen sources keep that original descriptor unchanged
        // in `source`, and put the current conversation in the separate launch.
        && effective.provider == known.launch.provider
        && known
            .launch
            .session_id
            .as_ref()
            .is_none_or(|id| effective.session_id.as_ref() == Some(id))
        && same_effective_recipe(&known.launch, effective)
}

fn same_effective_recipe(known: &crate::chat::Launch, effective: &crate::chat::Launch) -> bool {
    let mut confirmed = known.clone();
    confirmed.session_id.clone_from(&effective.session_id);
    match (confirmed.terminal_recipe(), effective.terminal_recipe()) {
        (Some(before), Some(after)) => before == after,
        // A retained Claude actor can precede its first conversation ID. There
        // is no identity normalization to permit in its recipe at that point.
        (None, None) => confirmed.session_id.is_none() && confirmed.recipe == effective.recipe,
        _ => false,
    }
}

fn digest(bytes: &[u8]) -> String {
    sha256_hex(bytes)
}

fn open_checkpoint(path: &Path) -> Result<Option<File>, String> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file()
        || metadata.uid() != crate::daemon::current_uid()
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
        || metadata.len() > LIMIT
    {
        return Err("Unsafe or oversized preparation evidence; recovery was refused".into());
    }
    Ok(Some(file))
}

fn read_checkpoint(path: &Path) -> Result<Option<Vec<u8>>, String> {
    open_checkpoint(path)?
        .map(|file| read_checkpoint_input(&file))
        .transpose()
}

fn read_checkpoint_input(file: &File) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    file.take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > LIMIT {
        return Err("Preparation evidence exceeds its byte limit".into());
    }
    Ok(bytes)
}

const CHECKPOINT_CUSTODY_PREFIX: &str = ".checkpoint-retirement.";

fn require_absent_checkpoint(path: &Path) -> Result<(), String> {
    if read_checkpoint(path)?.is_some() {
        return Err(EARLIER_CHECKPOINT_PRESENT.into());
    }
    let Some(custody) = checkpoint_custody(path)?.next().transpose()? else {
        return Ok(());
    };
    // The preparation caller can try mechanical completion without waiting
    // for a verifier that may itself be reading the serving daemon.
    match RetirementGuard::acquire_for(path, std::time::Duration::ZERO)? {
        RetirementAcquisition::Acquired(guard) => {
            guard.replay_checkpoint_claims(path, RetirementClaimScope::Any)?;
            if let Some(retained) = checkpoint_custody(path)?.next().transpose()? {
                return Err(unfinished_checkpoint_claim(&retained));
            }
            if read_checkpoint(path)?.is_some() {
                return Err(
                    "An upgrade checkpoint appeared during archival; its bytes were preserved"
                        .into(),
                );
            }
            Ok(())
        }
        RetirementAcquisition::Busy => Err(format!(
            "Another update helper is still retiring the earlier checkpoint in custody at {}. Its bytes were preserved; retry once that helper finishes",
            custody.display()
        )),
    }
}

fn checkpoint_custody(
    checkpoint: &Path,
) -> Result<impl Iterator<Item = Result<PathBuf, String>>, String> {
    let directory = checkpoint
        .parent()
        .ok_or("Upgrade checkpoint has no directory")?;
    let entries = fs::read_dir(directory).map_err(|error| error.to_string())?;
    Ok(entries.filter_map(|entry| match entry {
        Ok(entry)
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(CHECKPOINT_CUSTODY_PREFIX) =>
        {
            Some(Ok(entry.path()))
        }
        Ok(_) => None,
        Err(error) => Some(Err(error.to_string())),
    }))
}

fn unfinished_checkpoint_claim(custody: &Path) -> String {
    format!(
        "An earlier checkpoint remains in retirement custody at {}. Its bytes were preserved; inspect that evidence and the serving background service before another preparation",
        custody.display()
    )
}

fn executable_hash(path: &Path) -> Result<String, String> {
    hash_open_executable(&open_recovery_executable(path)?)
}

fn open_recovery_executable(path: &Path) -> Result<File, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file()
        || !crate::install_guard::trusted_executable_owner(metadata.uid())
        || metadata.len() > 512 * 1024 * 1024
    {
        return Err("The recovery background service executable is not trusted".into());
    }
    Ok(file)
}

fn hash_open_executable(file: &File) -> Result<String, String> {
    let mut hash = DigestWriter(Sha256::new());
    io::copy(&mut file.take(512 * 1024 * 1024 + 1), &mut hash).map_err(|e| e.to_string())?;
    Ok(hex(&hash.0.finalize()))
}

fn same_authority_path(left: &Path, right: &Path) -> bool {
    #[cfg(target_os = "linux")]
    return left == right;
    #[cfg(target_os = "macos")]
    left.canonicalize()
        .ok()
        .zip(right.canonicalize().ok())
        .is_some_and(|(left, right)| left == right)
}

fn clone_descriptor(fd: i32) -> io::Result<File> {
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(File::from(
        unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?,
    ))
}

#[cfg(target_os = "linux")]
fn descriptor_path(file: &File) -> io::Result<PathBuf> {
    fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(target_os = "macos")]
fn descriptor_path(file: &File) -> io::Result<PathBuf> {
    crate::descriptor::path_of(file)
}

fn validate_lock(file: &File, path: &Path) -> io::Result<()> {
    validate_lock_mode(file, path, "WRITE")
}

fn validate_lock_mode(file: &File, path: &Path, access: &str) -> io::Result<()> {
    validate_lock_inode(file, path)?;
    validate_lock_description(file, access)?;
    #[cfg(target_os = "macos")]
    validate_lock_inode(file, path)?;
    Ok(())
}

fn validate_lock_inode(file: &File, path: &Path) -> io::Result<()> {
    let actual = file.metadata()?;
    let expected = fs::symlink_metadata(path)?;
    if !actual.is_file()
        || actual.uid() != crate::daemon::current_uid()
        || actual.mode() & 0o077 != 0
        || actual.nlink() != 1
        || !expected.is_file()
        || actual.dev() != expected.dev()
        || actual.ino() != expected.ino()
    {
        return Err(io::Error::other(
            "Recovery lost its exact continuous update lease or fence",
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn validate_lock_description(file: &File, access: &str) -> io::Result<()> {
    if access == "READ" {
        // The inherited exclusive publication fence already prevents modern
        // window admission. Retain legacy-window exclusion by proving we
        // can hold a SH lock on this inode throughout recovery. An
        // independently held SH lock here prevents an EX owner from racing
        // the offered descriptor's acquisition or downgrade.
        crate::flock::require_lock_history(file)?;
        let independent = crate::descriptor::reopen(file, 0)?;
        for descriptor in [&independent, file] {
            // SAFETY: the descriptors remain live; neither flock blocks.
            if unsafe { libc::flock(descriptor.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        return Ok(());
    }
    crate::flock::verify_inherited_exclusive(file)
}

#[cfg(target_os = "linux")]
fn validate_lock_description(file: &File, access: &str) -> io::Result<()> {
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    if !info
        .lines()
        .filter_map(|line| line.strip_prefix("lock:"))
        .any(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            fields.len() == 8
                && fields[1..4] == ["FLOCK", "ADVISORY", access]
                && fields[6..8] == ["0", "EOF"]
        })
    {
        return Err(io::Error::other(
            "Recovery's inherited descriptor no longer owns its exclusive lease",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn sealed_receipt(authority: &Authority) -> io::Result<File> {
    use std::io::{Seek, SeekFrom};
    let bytes = serde_json::to_vec(authority).map_err(io::Error::other)?;
    if bytes.len() as u64 > LIMIT {
        return Err(io::Error::other("Recovery receipt exceeds its byte limit"));
    }
    let fd = unsafe {
        libc::memfd_create(
            c"cagents-update-recovery".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(&bytes)?;
    file.seek(SeekFrom::Start(0))?;
    if unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, SEALS) } == -1 {
        return Err(io::Error::last_os_error());
    }
    validate_sealed_descriptor(fd)?;
    Ok(file)
}

#[cfg(target_os = "linux")]
fn validate_sealed_descriptor(fd: i32) -> io::Result<()> {
    let seals = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
    if seals < 0 {
        return Err(io::Error::last_os_error());
    }
    if seals & SEALS != SEALS {
        return Err(io::Error::other("Update recovery receipt is not sealed"));
    }
    let file = clone_descriptor(fd)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != crate::daemon::current_uid()
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 0
        || metadata.len() > LIMIT
    {
        return Err(io::Error::other(
            "Update recovery receipt is not an owned bounded anonymous file",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn forward(command: &mut Command, files: [&File; 5]) -> io::Result<()> {
    let copies = files
        .map(|file| {
            let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 200) };
            if fd < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(unsafe { File::from_raw_fd(fd) })
            }
        })
        .into_iter()
        .collect::<io::Result<Vec<_>>>()?;
    command.env(ENV, RECEIPT_FD.to_string());
    unsafe {
        command.pre_exec(move || {
            for (file, target) in copies.iter().zip(RECEIPT_DESCRIPTORS) {
                if libc::dup2(file.as_raw_fd(), target) == -1
                    || libc::fcntl(target, libc::F_SETFD, 0) == -1
                {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    Ok(())
}

fn inherited() -> io::Result<&'static Mutex<Option<Inherited>>> {
    INHERITED
        .get_or_init(load_inherited)
        .as_ref()
        .map_err(|error| io::Error::new(error.kind(), error.to_string()))
}

#[cfg(target_os = "linux")]
fn load_inherited() -> io::Result<Mutex<Option<Inherited>>> {
    if std::env::var_os(ENV).is_none() {
        return Ok(Mutex::new(None));
    }
    if std::env::var(ENV).ok().as_deref() != Some("193") {
        return Err(io::Error::other(
            "Invalid inherited update recovery descriptor",
        ));
    }
    let mut files = Vec::new();
    for fd in RECEIPT_DESCRIPTORS {
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error());
        }
        files.push(unsafe { File::from_raw_fd(fd) });
    }
    let mut files = files.into_iter();
    Ok(Mutex::new(Some(Inherited {
        receipt: files.next().unwrap(),
        worker: files.next().unwrap(),
        fence: files.next().unwrap(),
        daemon: files.next().unwrap(),
        legacy: files.next().unwrap(),
    })))
}

#[cfg(target_os = "macos")]
fn load_inherited() -> io::Result<Mutex<Option<Inherited>>> {
    if std::env::var_os(ENV).is_some() {
        return Err(io::Error::other(
            "Darwin Prepared recovery requires the private standby channel",
        ));
    }
    Ok(Mutex::new(None))
}

pub(crate) fn initialize_inherited() -> io::Result<()> {
    inherited().map(|_| ())
}

pub fn has_inherited_receipt() -> io::Result<bool> {
    Ok(inherited()?
        .lock()
        .map_err(|_| io::Error::other("Update recovery descriptors are unavailable"))?
        .is_some())
}

/// A receipt grants no authority to a schema helper, scope launcher or other
/// intermediate executable. Bind forwarding to the selected daemon's path and
/// verified bytes before installing its recovery descriptor remapping hook. The daemon
/// still validates the receipt and all continuous ownership after exec.
#[cfg(target_os = "linux")]
pub(crate) fn forward_target_daemon(command: &mut Command) -> io::Result<()> {
    if let Some(receipt) = inherited()?
        .lock()
        .map_err(|_| io::Error::other("Update recovery descriptors are unavailable"))?
        .as_ref()
    {
        validate_forward_target(Path::new(command.get_program()), &receipt.receipt)?;
        forward(
            command,
            [
                &receipt.receipt,
                &receipt.worker,
                &receipt.fence,
                &receipt.daemon,
                &receipt.legacy,
            ],
        )?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) fn forward_target_daemon(_command: &mut Command) -> io::Result<()> {
    if has_inherited_receipt()? {
        return Err(io::Error::other(
            "Darwin Prepared authority cannot be forwarded to another process",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn validate_forward_target(selected: &Path, receipt: &File) -> io::Result<()> {
    validate_sealed_descriptor(receipt.as_raw_fd())?;
    let mut bytes = vec![0; receipt.metadata()?.len() as usize];
    // F_DUPFD shares an open-file description with the selected CLI and daemon.
    // Read by offset so forwarding never consumes another receiver's receipt.
    std::os::unix::fs::FileExt::read_exact_at(receipt, &mut bytes, 0)?;
    let authority: Authority = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    validate_authority_target(selected, &authority)
}

fn validate_authority_target(selected: &Path, authority: &Authority) -> io::Result<()> {
    if authority.version != 1
        || !selected.is_absolute()
        || !authority.target.is_absolute()
        || fs::canonicalize(selected)? != fs::canonicalize(&authority.target)?
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Update recovery may only be forwarded to its verified background service executable",
        ));
    }
    if executable_hash(selected).map_err(io::Error::other)? != authority.target_hash {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "The recovery background service executable changed after verification",
        ));
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RecoveryRecord {
    version: u16,
    #[serde(default)]
    origin: Origin,
    pub job: String,
    pub request_identity: String,
    job_request_hash: String,
    #[serde(default)]
    reviewed: Option<DaemonImpact>,
    #[serde(default)]
    windows: Vec<String>,
    pub source: HostSessionProof,
    pub checkpoint_hash: String,
    pub census: StoredCensus,
    pub adopted_terminals: Vec<TerminalId>,
    pub adopted_chats: Vec<TerminalId>,
    #[serde(default)]
    pub adopted_chat_descriptors: Vec<Session>,
    #[serde(default)]
    pub adopted_terminal_descriptors: Vec<crate::terminal_ipc::TerminalDescriptor>,
    #[serde(
        default,
        skip_serializing_if = "super::handoff::TerminalHistories::is_empty"
    )]
    terminal_histories: super::handoff::TerminalHistories,
    pub paused_terminals: Vec<TerminalId>,
    pub paused_chats: Vec<TerminalId>,
    pub settled: bool,
    pub successor: Option<HostSessionProof>,
    target_hash: String,
    #[serde(default)]
    target: Option<PathBuf>,
    /// Dropping either a successful or failed adoption releases only these
    /// duplicates, without unlocking the worker's continuous original fences.
    #[cfg(feature = "host")]
    #[serde(skip)]
    authority: Option<Continuity>,
}

fn decode_recovery_record(checkpoint: &Path, bytes: &[u8]) -> Result<RecoveryRecord, String> {
    let mut record: RecoveryRecord = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    super::handoff::Store::expand_terminal_witnesses(
        checkpoint,
        &mut record.adopted_terminal_descriptors,
        std::mem::take(&mut record.terminal_histories),
    )?;
    Ok(record)
}

fn valid_recovery_windows(windows: &[String]) -> bool {
    windows.len() <= 1024
        && windows
            .iter()
            .all(|slot| crate::instance::validate_window_slot(slot).is_ok())
        && windows.iter().collect::<BTreeSet<_>>().len() == windows.len()
}

fn recovery_name(hash: &str) -> String {
    format!("daemon-upgrade.recovery.{hash}.json")
}

/// Immutable identity of the originally settled outcome, never renewed
/// receipt authority. A later incarnation must authenticate its own holders.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettledWitness {
    pub checkpoint_hash: String,
    pub record_hash: String,
    pub target: PathBuf,
    pub target_hash: String,
    pub successor: HostSessionProof,
    pub adopted_chats: Vec<Session>,
    pub adopted_terminals: Vec<crate::terminal_ipc::TerminalDescriptor>,
}

/// Durable evidence that these exact Prepared bytes have already been handled.
/// This value carries no locks, receipt, or authority to replay or adopt owners.
#[derive(Clone, Debug)]
pub struct AlreadyRecovered {
    pub(crate) job: String,
    pub(crate) windows: Vec<String>,
    pub source: HostSessionProof,
    pub census: StoredCensus,
    pub paused_terminals: Vec<TerminalId>,
    pub paused_chats: Vec<TerminalId>,
    pub witness: SettledWitness,
    pub adopted_chat_descriptors: Vec<Session>,
    #[cfg(any(test, feature = "test-support"))]
    pub adopted_terminals: Vec<TerminalId>,
    checkpoint_path: PathBuf,
    daemon_binary: PathBuf,
    checkpoint_hash: String,
    outcome_hash: String,
}

fn validate_settled_record(
    record: &RecoveryRecord,
    checkpoint: &[u8],
    checkpoint_path: &Path,
    target: &Path,
) -> Result<(), String> {
    super::handoff::validate_checkpoint_at(checkpoint_path, checkpoint)?;
    let index: CheckpointIndex = serde_json::from_slice(checkpoint).map_err(|e| e.to_string())?;
    if record.checkpoint_hash != digest(checkpoint)
        || record.source != index.proof
        || index.phase != Phase::Prepared
    {
        return Err("Settled recovery does not match the exact Prepared checkpoint".into());
    }
    let authority = validate_settled_identity(record, checkpoint_path, target)?;
    if validate_checkpoint(&authority, checkpoint)? != Phase::Prepared {
        return Err("Settled recovery no longer names a Prepared checkpoint".into());
    }
    // Historical outcomes and completed archives can lack this capture. When
    // it exists, it is independent evidence for the outcome's original census.
    read_matching_acknowledged_capture(&authority)?;
    Ok(())
}

/// Metadata can select candidates for ordinary holder authentication. It is
/// never evidence that an archive exists or that the current census is usable.
fn validate_settled_identity(
    record: &RecoveryRecord,
    checkpoint_path: &Path,
    target: &Path,
) -> Result<Authority, String> {
    let job = uuid::Uuid::parse_str(&record.job).map_err(|e| e.to_string())?;
    if record.version != 2
        || !record.settled
        || job.to_string() != record.job
        || record.successor.as_ref().is_none_or(|proof| {
            !proof.is_complete()
                || proof == &record.source
                || proof.boot_id != record.source.boot_id
        })
        || record.target.as_deref() != Some(target)
        || target.file_name().is_none_or(|name| name != "cagentsd")
        || executable_hash(target)? != record.target_hash
    {
        return Err("Prepared checkpoint has no exact settled recovery for this background service; evidence was preserved".into());
    }
    validate_private_directory(
        checkpoint_path
            .parent()
            .ok_or("Prepared checkpoint has no directory")?,
    )?;
    let _ = record.recovery_census()?;
    record.validate_census()?;
    let layout = crate::update::locate(target).map_err(|e| e.to_string())?;
    let state = layout.prefix.join(".update");
    validate_private_directory(&state)?;
    let request = read_checkpoint(&state.join(format!("{}.request", record.job)))?
        .ok_or("Settled recovery's original update request disappeared")?;
    if digest(&request) != record.job_request_hash {
        return Err(
            "Settled recovery's original update request changed; evidence was preserved".into(),
        );
    }
    let authority = Authority {
        version: 1,
        origin: record.origin.clone(),
        job: record.job.clone(),
        request_identity: record.request_identity.clone(),
        job_request_hash: record.job_request_hash.clone(),
        reviewed: record.reviewed.clone(),
        source: record.source.clone(),
        census: record.census.clone(),
        windows: record.windows.clone(),
        expected: record
            .reviewed
            .as_ref()
            .map(checkpointed_owners)
            .unwrap_or_default(),
        checkpoint_path: checkpoint_path.to_owned(),
        checkpoint_hash: record.checkpoint_hash.clone(),
        worker_path: PathBuf::new(),
        fence_path: PathBuf::new(),
        legacy_path: PathBuf::new(),
        daemon_path: PathBuf::new(),
        target: target.to_owned(),
        target_hash: record.target_hash.clone(),
    };
    validate_request_origin(&authority, &request)?;
    let successor = record
        .successor
        .as_ref()
        .ok_or("Settled recovery has no successor")?;
    if record
        .adopted_chat_descriptors
        .iter()
        .map(|chat| chat.id)
        .collect::<BTreeSet<_>>()
        != record.adopted_chats.iter().copied().collect()
        || record.adopted_chat_descriptors.len() != record.adopted_chats.len()
        || record
            .adopted_terminal_descriptors
            .iter()
            .map(|terminal| terminal.session.id)
            .collect::<BTreeSet<_>>()
            != record.adopted_terminals.iter().copied().collect()
        || record.adopted_terminal_descriptors.len() != record.adopted_terminals.len()
        || record.adopted_chat_descriptors.iter().any(|chat| {
            !verified_chat(
                &record.census,
                chat,
                successor,
                &record.adopted_terminal_descriptors,
                target,
            )
        })
        || record
            .adopted_terminal_descriptors
            .iter()
            .any(|terminal| !verified_terminal(&record.census, terminal, successor, target))
    {
        return Err("Settled recovery lost the exact adopted owner descriptors".into());
    }
    record.validate_issued_chats()?;
    Ok(authority)
}

/// Classify exact settled history only. Orphan adoption still authenticates
/// every current holder and cannot execute a recipe based on this record.
pub fn classify_retained_prepared(
    checkpoint_path: &Path,
    daemon_binary: &Path,
) -> Result<Option<AlreadyRecovered>, String> {
    let Some(checkpoint) = read_checkpoint(checkpoint_path)? else {
        return Ok(None);
    };
    #[derive(Deserialize)]
    struct Phase {
        phase: String,
    }
    if serde_json::from_slice::<Phase>(&checkpoint)
        .map_err(|e| e.to_string())?
        .phase
        != "Prepared"
    {
        return Ok(None);
    }
    let hash = digest(&checkpoint);
    let bytes = read_checkpoint(&checkpoint_path.with_file_name(recovery_name(&hash)))?.ok_or(
        "Prepared checkpoint has no matching settled recovery record; evidence was preserved",
    )?;
    let record = decode_recovery_record(checkpoint_path, &bytes)?;
    let target = fs::canonicalize(daemon_binary).map_err(|e| e.to_string())?;
    validate_settled_record(&record, &checkpoint, checkpoint_path, &target)?;
    // Extra issued aliases are optional historical hints. The exact canonical
    // checkpoint and original settled record above remain the strict proof;
    // stale, unsafe or unsupported pointers must not veto their classification.
    let history = scoped_retirement(
        checkpoint_path,
        &target,
        Some(&record.source),
        Some(&record.checkpoint_hash),
    )
    .unwrap_or_else(|error| {
        tracing::warn!(%error, "optional prior retirement aliases were ignored");
        None
    });
    let additional = match history {
        Some((retired, proof, _)) => {
            if proof.outcome_sha256 != digest(&bytes) {
                return Err("Planned retirement changed the original outcome".into());
            }
            retired.adopted_chat_descriptors
        }
        None => Vec::new(),
    };
    Ok(Some(recovered_data(
        record,
        checkpoint_path,
        target,
        additional,
        digest(&bytes),
    )))
}

fn validate_reviewed(
    reviewed: &DaemonImpact,
    source: &HostSessionProof,
    identity: &str,
) -> Result<(), String> {
    let owners: BTreeSet<_> = reviewed
        .sessions
        .iter()
        .map(|item| (item.kind, item.id))
        .collect();
    if !source.is_complete()
        || reviewed.capability.proof != *source
        || owners.len() != reviewed.sessions.len()
        || digest(&serde_json::to_vec(reviewed).map_err(|e| e.to_string())?) != identity
    {
        return Err(
            "Recovery record changed the original reviewed source or request identity".into(),
        );
    }
    Ok(())
}

impl RecoveryRecord {
    /// Derive the paused view and identify its placeholder pages, preserving
    /// the stored census that authorizes the request.
    pub fn recovery_census(&self) -> Result<(Cow<'_, Census>, Vec<TerminalId>), String> {
        if matches!(self.origin, Origin::ExplicitRecovery { .. }) {
            return self.census.historical_recovery_census(&self.source);
        }
        self.census.validate_evidence(&self.source)?;
        Ok((Cow::Borrowed(&self.census), Vec::new()))
    }

    fn normalized_issued_chat(&self, descriptor: &Session) -> Session {
        let mut normalized = descriptor.clone();
        let Some(after) = normalized.terminal.as_mut() else {
            return normalized;
        };
        let Some(before) = self
            .census
            .chats
            .iter()
            .find(|known| known.id == descriptor.id)
            .and_then(|known| known.terminal.as_ref())
        else {
            return normalized;
        };
        if recovered_terminal(before, after) {
            return normalized;
        }
        // The original settled descriptor already proved this exact console
        // replacement recipe. Later aliases can rotate its serving proof, but
        // cannot choose another executable, allocation, arguments or account.
        if self.adopted_chat_descriptors.iter().any(|issued| {
            issued.id == descriptor.id
                && issued
                    .terminal
                    .as_ref()
                    .is_some_and(|terminal| recovered_terminal(terminal, after))
        }) && self.target.as_deref().is_some_and(|target| {
            self.adopted_terminal_descriptors.iter().any(|terminal| {
                recovered_terminal(&terminal.session, after)
                    && verified_console_terminal(&self.census, before, terminal, target)
            })
        }) {
            after.launch.program.clone_from(&before.launch.program);
        }
        normalized
    }

    fn validate_issued_chats(&self) -> Result<(), String> {
        self.validate_additional_issued_chats(&[])
    }
    fn validate_additional_issued_chats(&self, additional: &[Session]) -> Result<(), String> {
        let mut issued = BTreeSet::new();
        for (descriptor, later) in self
            .adopted_chat_descriptors
            .iter()
            .map(|chat| (chat, false))
            .chain(additional.iter().map(|chat| (chat, true)))
        {
            let proof = descriptor
                .proof
                .as_ref()
                .ok_or("Recovered chat alias has no issued host proof")?;
            let normalized = self.normalized_issued_chat(descriptor);
            if !proof.is_complete()
                || (!later && self.successor.as_ref() != Some(proof))
                || proof.boot_id != self.source.boot_id
                || !self.adopted_chats.contains(&descriptor.id)
                || !self
                    .census
                    .chats
                    .iter()
                    .any(|known| recovered_chat(known, &normalized, proof))
                || later
                    && !self
                        .census
                        .chats
                        .iter()
                        .any(|known| captured_chat_alias(&self.census, known, &normalized, proof))
                || !issued.insert((
                    descriptor.id,
                    digest(&serde_json::to_vec(proof).map_err(|e| e.to_string())?),
                ))
            {
                return Err(
                    "Recovery chat descriptor changed its original owner or issued host proof"
                        .into(),
                );
            }
        }
        if self.adopted_chats.iter().any(|id| {
            !self
                .adopted_chat_descriptors
                .iter()
                .any(|chat| chat.id == *id)
        }) {
            return Err("Recovery lacks the exact issued descriptor for an adopted chat".into());
        }
        Ok(())
    }

    fn validate_census(&self) -> Result<(), String> {
        fn complete(
            expected: BTreeSet<TerminalId>,
            adopted: &[TerminalId],
            paused: &[TerminalId],
        ) -> bool {
            let live: BTreeSet<_> = adopted.iter().copied().collect();
            let absent: BTreeSet<_> = paused.iter().copied().collect();
            live.len() == adopted.len()
                && absent.len() == paused.len()
                && live.is_disjoint(&absent)
                && live.union(&absent).copied().collect::<BTreeSet<_>>() == expected
        }
        if !complete(
            self.census.terminal_ids(),
            &self.adopted_terminals,
            &self.paused_terminals,
        ) || !complete(
            self.census.chats.iter().map(|source| source.id).collect(),
            &self.adopted_chats,
            &self.paused_chats,
        ) {
            return Err("Recovery did not account for every exact original pane owner without adding another".into());
        }
        Ok(())
    }
}

#[cfg(feature = "host")]
pub fn take_for_host() -> Result<Option<RecoveryRecord>, String> {
    let Some(mut inherited) = inherited()
        .map_err(|e| e.to_string())?
        .lock()
        .map_err(|_| "Update recovery descriptors are unavailable")?
        .take()
    else {
        return Ok(None);
    };
    let authority = inherited.take_authority()?;
    let record = RecoveryRecord {
        version: 2,
        terminal_histories: Default::default(),
        origin: authority.origin,
        job: authority.job,
        request_identity: authority.request_identity,
        job_request_hash: authority.job_request_hash,
        reviewed: authority.reviewed,
        windows: authority.windows,
        source: authority.source,
        checkpoint_hash: authority.checkpoint_hash,
        census: authority.census,
        adopted_terminals: Vec::new(),
        adopted_chats: Vec::new(),
        adopted_chat_descriptors: Vec::new(),
        adopted_terminal_descriptors: Vec::new(),
        paused_terminals: Vec::new(),
        paused_chats: Vec::new(),
        settled: false,
        successor: None,
        target_hash: authority.target_hash,
        target: Some(authority.target),
        authority: Some(Continuity {
            inherited,
            paths: [
                authority.worker_path,
                authority.fence_path,
                authority.legacy_path,
                authority.daemon_path,
            ],
        }),
    };
    #[cfg(target_os = "macos")]
    record.validate_continuity()?;
    record.claim()?;
    Ok(Some(record))
}

#[cfg(feature = "host")]
impl Inherited {
    #[cfg(target_os = "linux")]
    fn take_authority(&mut self) -> Result<Authority, String> {
        use std::io::{Seek, SeekFrom};
        validate_sealed_descriptor(self.receipt.as_raw_fd()).map_err(|e| e.to_string())?;
        self.receipt
            .seek(SeekFrom::Start(0))
            .map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        (&mut self.receipt)
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() as u64 > LIMIT {
            return Err("Update recovery receipt exceeds its byte limit".into());
        }
        let authority = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        self.validate_received(&authority, Phase::Prepared)?;
        Ok(authority)
    }

    #[cfg(target_os = "macos")]
    fn take_authority(&mut self) -> Result<Authority, String> {
        let authority = self
            .authority
            .take()
            .ok_or("Prepared authority was already consumed")?;
        // The private transfer checked the request and exact mapped target
        // before admission. The checkpoint must still name the same bytes.
        validate_received_checkpoint(&authority, Phase::Prepared)?;
        Ok(authority)
    }

    fn validate_received(&self, authority: &Authority, phase: Phase) -> Result<(), String> {
        validate_host_context(authority)?;
        if authority.version != 1
            || fs::canonicalize(&authority.target).map_err(|e| e.to_string())?
                != fs::canonicalize(
                    crate::process::current_executable().map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?
        {
            return Err(
                "Update recovery receipt names a different background service executable".into(),
            );
        }
        #[cfg(target_os = "linux")]
        if executable_hash(&authority.target)? != authority.target_hash {
            return Err(
                "Update recovery receipt names a different background service executable".into(),
            );
        }
        #[cfg(target_os = "macos")]
        {
            let expected = authority
                .reviewed
                .as_ref()
                .map(checkpointed_owners)
                .unwrap_or_default();
            if authority.expected != expected {
                return Err("Prepared authority changed its reviewed checkpoint owners".into());
            }
            let executable = open_recovery_executable(&authority.target)?;
            let selected = executable.metadata().map_err(|e| e.to_string())?;
            let mapped = crate::process::mapped_region_identity(
                std::process::id(),
                crate::process::own_code_address(),
            )
            .map_err(|e| e.to_string())?;
            if mapped != (selected.dev(), selected.ino())
                || hash_open_executable(&executable)? != authority.target_hash
            {
                return Err(
                    "Prepared authority targets a different mapped background service image".into(),
                );
            }
        }
        for (file, path) in [
            (&self.worker, &authority.worker_path),
            (&self.fence, &authority.fence_path),
            (&self.daemon, &authority.daemon_path),
        ] {
            validate_lock(file, path).map_err(|e| e.to_string())?;
        }
        validate_lock_mode(&self.legacy, &authority.legacy_path, "READ")
            .map_err(|e| e.to_string())?;
        let paths = crate::daemon::RuntimePaths::discover().map_err(|e| e.to_string())?;
        if !same_authority_path(&authority.daemon_path, &paths.lock) {
            return Err("Recovery inherited a different background service namespace".into());
        }
        validate_received_checkpoint(authority, phase)
    }
}

fn read_matching_acknowledged_capture(authority: &Authority) -> Result<Option<Vec<u8>>, String> {
    if !matches!(authority.origin, Origin::AcknowledgedPrepare) {
        return Ok(None);
    }
    let path = bound_capture_path(&authority.checkpoint_path, &authority.checkpoint_hash);
    let Some(bytes) = read_checkpoint(&path)? else {
        return Ok(None);
    };
    let capture: CapturedCensus =
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    if !matches!(capture.producer, Some(CaptureProducer::Acknowledged { job, request_hash })
        if job == authority.job && request_hash == authority.job_request_hash)
        || capture.source != authority.source
        || capture.checkpoint_hash.as_deref() != Some(authority.checkpoint_hash.as_str())
        || capture.windows != authority.windows
        || !capture
            .census
            .same_bytes(&authority.census)
            .map_err(|error| error.to_string())?
    {
        return Err(
            "Prepared authority changed its acknowledged inventory or saved windows".into(),
        );
    }
    Ok(Some(bytes))
}

#[cfg(any(target_os = "macos", test))]
fn validate_acknowledged_capture(authority: &Authority) -> Result<Option<String>, String> {
    let capture = read_matching_acknowledged_capture(authority)?;
    if capture.is_none() && matches!(authority.origin, Origin::AcknowledgedPrepare) {
        return Err("Prepared authority has no acknowledged inventory capture".into());
    }
    Ok(capture.map(|bytes| digest(&bytes)))
}

#[cfg(all(target_os = "macos", feature = "host"))]
pub(crate) fn accept_standby_authority(
    authority: Authority,
    [worker, fence, legacy]: [File; STANDBY_RECEIPT_DESCRIPTORS],
    daemon: File,
) -> io::Result<()> {
    if std::env::var_os(ENV).is_some() {
        return Err(io::Error::other(
            "Prepare receipt was already inherited from another source",
        ));
    }
    let mut received = Inherited {
        authority: None,
        worker,
        fence,
        legacy,
        daemon,
    };
    received
        .validate_received(&authority, Phase::Prepared)
        .and_then(|()| validate_acknowledged_capture(&authority))
        .map_err(io::Error::other)?;
    received.authority = Some(authority);
    INHERITED
        .set(Ok(Mutex::new(Some(received))))
        .map_err(|_| io::Error::other("Prepared receipt was already initialized"))
}

#[cfg(feature = "host")]
impl RecoveryRecord {
    fn name(&self) -> String {
        recovery_name(&self.checkpoint_hash)
    }
    pub fn validate_continuity(&self) -> Result<(), String> {
        let held = self
            .authority
            .as_ref()
            .ok_or("Recovery no longer owns its continuous authority")?;
        for (file, path) in [
            (&held.inherited.worker, &held.paths[0]),
            (&held.inherited.fence, &held.paths[1]),
            (&held.inherited.daemon, &held.paths[3]),
        ] {
            validate_lock(file, path).map_err(|e| e.to_string())?;
        }
        validate_lock_mode(&held.inherited.legacy, &held.paths[2], "READ")
            .map_err(|e| e.to_string())
    }
    fn save(&mut self) -> Result<(), String> {
        let store = super::handoff::Store::discover()?;
        let mut descriptors = self.adopted_terminal_descriptors.clone();
        let histories = store.compact_terminal_witnesses(&mut descriptors)?;
        let original = std::mem::replace(&mut self.adopted_terminal_descriptors, descriptors);
        self.terminal_histories = histories;
        let bytes = serde_json::to_vec(self);
        self.terminal_histories.clear();
        self.adopted_terminal_descriptors = original;
        let bytes = bytes.map_err(|e| e.to_string())?;
        if bytes.len() as u64 > LIMIT {
            return Err("Recovery evidence exceeds its byte limit".into());
        }
        store.write_named(&self.name(), &bytes)
    }
    fn claim(&self) -> Result<(), String> {
        let store = super::handoff::Store::discover()?;
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        if bytes.len() as u64 > LIMIT {
            return Err("Recovery evidence exceeds its byte limit".into());
        }
        // Publish the whole claim before adopting work. An interrupted write
        // leaves the canonical claim absent, so it cannot consume the receipt.
        store.create_named(&self.name(), &bytes).map_err(|error| {
            format!("This recovery receipt could not be claimed. Existing recovery evidence was preserved: {error}")
        })
    }
    pub fn finish(mut self, successor: &HostSessionProof) -> Result<Self, String> {
        self.validate_continuity()?;
        self.validate_census()?;
        self.adopted_terminal_descriptors = std::mem::take(&mut self.adopted_terminal_descriptors)
            .into_iter()
            .map(proof_terminal_descriptor)
            .collect();
        self.successor = Some(successor.clone());
        self.validate_issued_chats()?;
        self.settled = true;
        self.save()?;
        drop(self.authority.take());
        Ok(self)
    }
}

/// Tests join real holder authentication to the ordinary read-only proof
/// consumer without fabricating a live receipt or automatic source ACK.
#[cfg(all(any(test, feature = "test-support"), feature = "host"))]
pub fn fixture_settled_outcome(
    checkpoint: &Path,
    target: &Path,
    source: &HostSessionProof,
    census: Census,
    serving: &HostSessionProof,
    terminals: &[crate::terminal_ipc::TerminalDescriptor],
    chats: &[Session],
) -> Result<PathBuf, String> {
    let bytes = read_checkpoint(checkpoint)?.ok_or("Fixture has no checkpoint")?;
    super::handoff::validate_checkpoint_at(checkpoint, &bytes)?;
    census.validate_evidence(source)?;
    let mut census = StoredCensus::from(census);
    census.freeze().map_err(|error| error.to_string())?;
    let census_hash = census.hash().map_err(|error| error.to_string())?;
    let target = fs::canonicalize(target).map_err(|e| e.to_string())?;
    let state = crate::update::locate(&target)
        .map_err(|e| e.to_string())?
        .prefix
        .join(".update");
    crate::secure_file::prepare_private_directory(&state).map_err(|e| e.to_string())?;
    let job = uuid::Uuid::new_v4().to_string();
    let hash = digest(&bytes);
    let request = ManualRequest {
        version: 1,
        job: job.clone(),
        checkpoint: hash.clone(),
        source: source.clone(),
        target: target.clone(),
        target_hash: executable_hash(&target)?,
        census_hash: census_hash.clone(),
        windows: Vec::new(),
    };
    let request = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
    let mut request_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(state.join(format!("{job}.request")))
        .map_err(|e| e.to_string())?;
    request_file
        .write_all(&request)
        .and_then(|_| request_file.sync_all())
        .map_err(|e| e.to_string())?;
    let live_terminals: BTreeSet<_> = terminals
        .iter()
        .map(|terminal| terminal.session.id)
        .collect();
    let live_chats: BTreeSet<_> = chats.iter().map(|chat| chat.id).collect();
    let record = RecoveryRecord {
        version: 2,
        terminal_histories: Default::default(),
        origin: Origin::ExplicitRecovery {
            checkpoint: hash.clone(),
        },
        job: job.clone(),
        request_identity: digest(&request),
        job_request_hash: digest(&request),
        reviewed: None,
        windows: Vec::new(),
        source: source.clone(),
        checkpoint_hash: hash.clone(),
        census: census.clone(),
        adopted_terminals: live_terminals.iter().copied().collect(),
        adopted_chats: live_chats.iter().copied().collect(),
        adopted_terminal_descriptors: terminals
            .iter()
            .cloned()
            .map(proof_terminal_descriptor)
            .collect(),
        adopted_chat_descriptors: chats.to_vec(),
        paused_terminals: census
            .terminal_ids()
            .difference(&live_terminals)
            .copied()
            .collect(),
        paused_chats: census
            .chats
            .iter()
            .filter(|chat| !live_chats.contains(&chat.id))
            .map(|chat| chat.id)
            .collect(),
        settled: true,
        successor: Some(serving.clone()),
        target_hash: executable_hash(&target)?,
        target: Some(target.clone()),
        authority: None,
    };
    validate_settled_record(&record, &bytes, checkpoint, &target)?;
    persist_bound_capture(
        checkpoint,
        &CapturedCensus {
            producer: Some(CaptureProducer::ExplicitCensus {
                transaction: job,
                census_hash,
            }),
            source: source.clone(),
            checkpoint_hash: Some(hash.clone()),
            census,
            windows: Vec::new(),
        },
    )?;
    let path = checkpoint.with_file_name(recovery_name(&hash));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .map_err(|e| e.to_string())?;
    file.write_all(&serde_json::to_vec(&record).map_err(|e| e.to_string())?)
        .and_then(|_| file.sync_all())
        .map_err(|e| e.to_string())?;
    File::open(path.parent().ok_or("Fixture has no checkpoint directory")?)
        .and_then(|directory| directory.sync_all())
        .map_err(|e| e.to_string())?;
    Ok(path)
}

#[cfg(test)]
mod tests;
