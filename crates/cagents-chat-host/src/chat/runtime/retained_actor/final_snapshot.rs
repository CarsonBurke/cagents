//! Exact bounded final publication retained until host cleanup is acknowledged.
#[cfg(test)]
use super::transport::RemoteActor;
use super::transport::{ActorIdentity, PROTOCOL, RetirementReceipt, payload_digest};
use super::{MAX_FRAME, execution_exit};
use crate::{
    chat::{
        self, Snapshot,
        failure::{HISTORY_NOT_KEPT, HISTORY_NOT_KEPT_PAUSED, NO_EARLIER_TRANSCRIPT},
    },
    daemon::holder_registry::{self as registry, Kind, Record},
    model::HostSessionProof,
};
use serde::{Deserialize, Serialize};
mod storage;
pub use storage::{collect as collect_storage, start as start_storage};

pub fn export_for_downgrade() -> Result<(), String> {
    let boot = crate::daemon::read_boot_id().map_err(|error| error.to_string())?;
    storage::export(&boot)
}
use std::os::unix::fs::OpenOptionsExt;
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
};
/// Observation is not retirement authority. Only the validated capsule grants
/// a caller access to the authenticated, fully joined retirement descriptor.
#[derive(Debug)]
pub enum RetirementInspection {
    Running,
    ExitedUnproved,
    Verified(VerifiedRetirement),
}
/// Boxed so the inspection, and each owner that carries one, stays small.
#[derive(Debug)]
pub struct VerifiedRetirement {
    receipt: Box<RetirementReceipt>,
    claude_settings: Option<crate::chat::protocol::claude::ResumeSettings>,
    antigravity_settings: Option<Box<crate::chat::protocol::acp::antigravity::ResumeSettings>>,
    queued_messages: Option<Vec<chat::QueuedMessage>>,
    queue_digest: Option<[u8; 32]>,
    queue_confirmed: bool,
}
impl VerifiedRetirement {
    pub fn receipt(&self) -> &RetirementReceipt {
        &self.receipt
    }

    pub fn claude_settings(&self) -> Option<&crate::chat::protocol::claude::ResumeSettings> {
        self.claude_settings.as_ref()
    }

    pub fn antigravity_settings(
        &self,
    ) -> Option<&crate::chat::protocol::acp::antigravity::ResumeSettings> {
        self.antigravity_settings.as_deref()
    }

    /// The immutable final queue is replayable only by an exact issued
    /// descriptor of this actor when its exit queue was actually attested.
    /// It is never input to the successor.
    pub fn queue_for(&self, source: &chat::Session) -> Option<chat::ExitedQueue> {
        if source != &self.receipt.source && !self.receipt.previous_sources.contains(source) {
            return None;
        }
        Some(chat::ExitedQueue {
            messages: recovery_queue(
                &self.receipt.identity.record,
                self.queue_digest,
                self.queue_confirmed,
                self.queued_messages.as_deref(),
            )?,
            confirmed_session: self.receipt.confirmed_session.clone(),
            account_scope: self
                .receipt
                .launch_account_scope
                .as_ref()
                .ok()
                .map(crate::account::scope::LaunchAccountScope::queue_fingerprint),
        })
    }

    /// An update must distinguish exact held input from an optimistic
    /// display queue from a helper that could not attest delivery.
    pub fn confirmed_queue_for(&self, source: &chat::Session) -> Option<chat::ExitedQueue> {
        self.queue_for(source)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn into_receipt(self) -> RetirementReceipt {
        *self.receipt
    }
}

/// The newest messages of a conversation that ended while the window its
/// readers share was elsewhere in it. Everything else about the conversation
/// is in the final snapshot, which holds that window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Newest {
    items: Vec<std::sync::Arc<chat::Item>>,
    text_copy_sources: chat::TextCopySources,
    has_earlier: bool,
    history: chat::HistoryExtent,
}

impl Newest {
    pub(super) fn of(snapshot: Snapshot) -> Self {
        Self {
            items: snapshot.items,
            text_copy_sources: snapshot.text_copy_sources,
            has_earlier: snapshot.has_earlier,
            history: snapshot.history,
        }
    }
    pub(super) fn history_mut(&mut self) -> &mut chat::HistoryExtent {
        &mut self.history
    }
    /// `last`, the final snapshot, with these messages for its window.
    pub(super) fn shown_in(&self, last: &Snapshot) -> Snapshot {
        Snapshot {
            items: self.items.clone(),
            text_copy_sources: self.text_copy_sources.clone(),
            has_earlier: self.has_earlier,
            has_later: false,
            history: self.history,
            ..last.clone()
        }
    }
}

/// The window that a reader's `command` moves an ended conversation to from
/// `shown`. What its helper left is two windows, which may not meet: the one
/// its readers shared as it ended, `left`, and its `newest` messages. Each
/// says how far into the conversation it is, so whatever lies between them
/// stays a gap of its size rather than being passed over.
///
/// Neither window has a next page. A reader who goes on past one looks at the
/// space beside it, and seeks from there. `paused` is whether a message
/// resumes the conversation, and with it what lies between them.
pub(super) fn page(
    command: &chat::Command,
    shown: &Snapshot,
    left: Option<&Snapshot>,
    newest: Option<&Newest>,
    paused: bool,
) -> Result<Snapshot, String> {
    let not_kept = if paused {
        HISTORY_NOT_KEPT_PAUSED
    } else {
        HISTORY_NOT_KEPT
    };
    let last = match newest {
        Some(newest) => Some(newest.shown_in(shown)),
        None => (!shown.has_later).then(|| shown.clone()),
    };
    match command {
        chat::Command::Refresh => last.ok_or_else(|| not_kept.into()),
        chat::Command::Seek { index } => {
            let left = left.map(|left| Snapshot {
                items: left.items.clone(),
                text_copy_sources: left.text_copy_sources.clone(),
                has_earlier: left.has_earlier,
                has_later: left.has_later,
                history: left.history,
                ..shown.clone()
            });
            [last, left, Some(shown.clone())]
                .into_iter()
                .flatten()
                .find(|window| holds(window, *index))
                .ok_or_else(|| not_kept.into())
        }
        // The pane takes these two as nothing to load there, and says nothing.
        chat::Command::LoadLater => Err("No newer cached transcript is available".into()),
        chat::Command::LoadEarlier if !shown.has_earlier || shown.history.before > 0 => {
            Err(NO_EARLIER_TRANSCRIPT.into())
        }
        _ => Err(not_kept.into()),
    }
}

/// Whether the conversation's item at `index` is in `window`, or would be
/// after its newest.
fn holds(window: &Snapshot, index: u64) -> bool {
    fn whole(id: &str) -> &str {
        chat::TranscriptPart::parse(id).map_or(id, |part| part.item)
    }
    // A long message is one item, however many rows it has.
    let items = window
        .items
        .chunk_by(|row, next| whole(&row.id) == whole(&next.id))
        .count() as u64;
    index
        .checked_sub(window.history.before)
        .is_some_and(|offset| !window.has_later || offset < items)
}

/// The most a final publication takes with [`Newest`] in it. One reply carries
/// both along with the actor's metadata, so this stays well below a frame.
const MAX_WITH_NEWEST: usize = MAX_FRAME / 2;

#[derive(Serialize, Deserialize)]
struct Receipt {
    #[serde(
        default = "super::transport::legacy_installed",
        skip_serializing_if = "super::transport::is_installed"
    )]
    installed: bool,
    identity: ActorIdentity,
    proof: HostSessionProof,
    source: chat::Session,
    previous_sources: Vec<chat::Session>,
    paired_holder: Option<crate::terminal::holder::Record>,
    launch_account_scope: Result<crate::account::scope::LaunchAccountScope, String>,
    confirmed_session: Option<String>,
    #[serde(deserialize_with = "super::reading::told")]
    snapshot: Snapshot,
    /// Absent where the snapshot holds the newest messages itself, where both
    /// would not fit, and from an older helper.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::reading::newest"
    )]
    newest: Option<Newest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claude_settings: Option<crate::chat::protocol::claude::ResumeSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    antigravity_settings: Option<crate::chat::protocol::acp::antigravity::ResumeSettings>,
    #[cfg(target_os = "macos")]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    detached_cleanup_proved: bool,
    /// The snapshot was reduced after retirement and is no transcript. Older
    /// readers ignore this field, which is safe because none of them reads a
    /// retired receipt's snapshot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    compacted: bool,
    /// Older compactors discarded all queue entries. Their default-empty
    /// snapshot cannot prove that the provider really held no messages.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    queue_retained: bool,
    /// Exact input is separate from the bounded transcript, so old readers can
    /// still read and validate the final receipt without recovering the queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    queue_digest: Option<[u8; 32]>,
    /// When the confirmed queue fits exactly in the final snapshot, no
    /// separate queue file is needed. Missing means it was never attested.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    queue_confirmed: bool,
}

impl Receipt {
    fn final_queue(self) -> Option<Vec<chat::QueuedMessage>> {
        (!self.compacted || self.queue_retained).then_some(self.snapshot.queued_messages)
    }
    /// What is published of it, without the newest messages where they would
    /// make it too large.
    fn published(&mut self) -> Result<Vec<u8>, String> {
        let encode = |receipt: &Self| serde_json::to_vec(receipt).map_err(|e| e.to_string());
        let bytes = encode(self)?;
        if self.newest.is_none() || bytes.len() <= MAX_WITH_NEWEST {
            return Ok(bytes);
        }
        self.newest = None;
        encode(self)
    }
}
fn path(record: &Record) -> Result<PathBuf, String> {
    Ok(registry::directory(Kind::Native)?.join(format!(
        "{}-{}-{}.final",
        record.terminal, record.holder.pid, record.holder.start
    )))
}
/// Returns the newest messages it published beside `snapshot`.
pub(super) fn save(
    installed: bool,
    identity: &ActorIdentity,
    proof: &HostSessionProof,
    source: &chat::Session,
    previous_sources: &[chat::Session],
    paired_holder: Option<&crate::terminal::holder::Record>,
    scope: Result<&crate::account::scope::LaunchAccountScope, &str>,
    confirmed_session: Option<&str>,
    snapshot: &Snapshot,
    newest: Option<Newest>,
    queue_digest: Option<[u8; 32]>,
    queue_confirmed: bool,
    claude_settings: Option<crate::chat::protocol::claude::ResumeSettings>,
    antigravity_settings: Option<crate::chat::protocol::acp::antigravity::ResumeSettings>,
    #[cfg(target_os = "macos")] detached_cleanup_proved: bool,
) -> Result<Option<Newest>, String> {
    let mut receipt = Receipt {
        installed,
        identity: identity.clone(),
        proof: proof.clone(),
        source: source.clone(),
        previous_sources: previous_sources.to_vec(),
        paired_holder: paired_holder.cloned(),
        launch_account_scope: scope.cloned().map_err(str::to_owned),
        confirmed_session: confirmed_session.map(str::to_owned),
        snapshot: snapshot.clone(),
        newest,
        claude_settings,
        antigravity_settings,
        #[cfg(target_os = "macos")]
        detached_cleanup_proved,
        compacted: false,
        queue_retained: false,
        queue_digest,
        queue_confirmed,
    };
    let bytes = receipt.published()?;
    if bytes.len() > MAX_FRAME - 64 * 1024 {
        return Err(
            "The final retained publication exceeds the private bounded snapshot capacity".into(),
        );
    }
    let path = path(&identity.record)?;
    #[cfg(target_os = "macos")]
    let path = if detached_cleanup_proved {
        path
    } else {
        path.with_extension("final-spared")
    };
    storage::publish(&path, proof, &bytes)?;
    Ok(receipt.newest)
}

fn save_at(path: &Path, bytes: &[u8]) -> Result<(), String> {
    save_with_prefix(path, bytes, ".actor-final-")
}

/// Atomic within a boot. No reader survives reboot, and fsync on a close or
/// retire request can outlast its deadline (#2180).
fn save_with_prefix(path: &Path, bytes: &[u8], prefix: &str) -> Result<(), String> {
    let parent = path.parent().ok_or("Missing final snapshot directory")?;
    let temporary = parent.join(format!("{prefix}{}", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&temporary)
            .map_err(|error| error.to_string())?;
        file.write_all(bytes).map_err(|error| error.to_string())?;
        std::fs::rename(&temporary, path).map_err(|error| error.to_string())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}
fn recovery_path(record: &Record) -> Result<PathBuf, String> {
    Ok(path(record)?.with_extension("final-queue"))
}

pub(super) fn save_recovery_queue(
    record: &Record,
    messages: &[chat::QueuedMessage],
) -> Result<[u8; 32], String> {
    let size =
        postcard::experimental::serialized_size(messages).map_err(|error| error.to_string())?;
    if size > MAX_FRAME {
        return Err("The final retained input queue exceeds its recovery limit".into());
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| "Could not allocate the final retained input queue")?;
    bytes.resize(size, 0);
    postcard::to_slice(messages, &mut bytes).map_err(|error| error.to_string())?;
    // Publish the body before a reader can see a final receipt that names it.
    let digest = payload_digest(&bytes);
    save_at(&recovery_path(record)?, &bytes)?;
    Ok(digest)
}

pub(super) fn read_recovery_queue(
    record: &Record,
    expected_digest: [u8; 32],
) -> Result<Vec<chat::QueuedMessage>, String> {
    let file = crate::secure_file::open_existing_private_file_readonly(&recovery_path(record)?)
        .map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    file.take((MAX_FRAME + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > MAX_FRAME || payload_digest(&bytes) != expected_digest {
        return Err("The final retained input queue does not match its receipt".into());
    }
    postcard::from_bytes(&bytes).map_err(|error| error.to_string())
}

fn recovery_queue(
    record: &Record,
    digest: Option<[u8; 32]>,
    confirmed: bool,
    previews: Option<&[chat::QueuedMessage]>,
) -> Option<Vec<chat::QueuedMessage>> {
    if let Some(digest) = digest {
        match read_recovery_queue(record, digest) {
            Ok(messages) => return Some(messages),
            Err(error) => {
                tracing::warn!(%error, session = %record.terminal, "Could not read the exact retired input queue");
                // Prefer unknown to a stale display queue when a distinct
                // authenticated recovery projection was supposed to exist.
                return None;
            }
        }
    }
    if !confirmed {
        return None;
    }
    previews.map(<[chat::QueuedMessage]>::to_vec)
}

pub(super) fn read_exited_recovery_queue(
    identity: &ActorIdentity,
    proof: &HostSessionProof,
    source: &chat::Session,
) -> Result<Option<Vec<chat::QueuedMessage>>, String> {
    let receipt = read_receipt(&identity.record)?;
    validate_publication(&receipt, identity, proof, source)?;
    let digest = receipt.queue_digest;
    let confirmed = receipt.queue_confirmed;
    Ok(recovery_queue(
        &identity.record,
        digest,
        confirmed,
        receipt.final_queue().as_deref(),
    ))
}

/// Strictly reads the recovery queue published for a retired actor without
/// mutating any files. Any missing, corrupted, or digest-mismatched
/// `.final-queue` payload returns `Err` rather than `Ok(None)`.
pub(super) fn read_exited_recovery_queue_strict(
    identity: &ActorIdentity,
    proof: &HostSessionProof,
    source: &chat::Session,
) -> Result<Option<Vec<chat::QueuedMessage>>, String> {
    let receipt = read_receipt(&identity.record)?;
    validate_publication(&receipt, identity, proof, source)?;
    if let Some(digest) = receipt.queue_digest {
        return read_recovery_queue(&identity.record, digest).map(Some);
    }
    // What the window showed is not proof of what the provider held.
    if !receipt.queue_confirmed {
        return Ok(None);
    }
    Ok(receipt.final_queue())
}

/// Clears the recovery queue recorded in an already-published final receipt
/// on disk after custody has durably moved off the retired actor.
pub(super) fn clear_recovery_queue(
    identity: &ActorIdentity,
    proof: &HostSessionProof,
    source: &chat::Session,
) -> Result<(), String> {
    let record = &identity.record;
    let final_receipt = path(record)?;
    let _gate = storage::edit(&final_receipt)?;
    let Some((file, receipt_path)) = storage::open(record)? else {
        return Ok(());
    };
    let mut receipt = read_publication(file)?;
    validate_publication(&receipt, identity, proof, source)?;
    receipt.queue_digest = None;
    receipt.queue_confirmed = false;
    receipt.snapshot.queued_messages.clear();
    let bytes = receipt.published()?;
    storage::save(&receipt_path, &bytes)?;
    match std::fs::remove_file(recovery_path(record)?) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    Ok(())
}

pub(super) fn read(
    identity: &ActorIdentity,
    proof: &HostSessionProof,
    source: &chat::Session,
) -> Result<(Snapshot, Option<Newest>), String> {
    let receipt = read_receipt(&identity.record)?;
    validate_publication(&receipt, identity, proof, source)?;
    if receipt.compacted {
        return Err("The retired actor's final transcript was already released".into());
    }
    Ok((receipt.snapshot, receipt.newest))
}
fn read_receipt(record: &Record) -> Result<Receipt, String> {
    read_receipt_if_published(record)?
        .ok_or_else(|| "The helper has not published its final retained snapshot".into())
}
fn read_receipt_if_published(record: &Record) -> Result<Option<Receipt>, String> {
    storage::open(record)?
        .map(|(file, _)| read_publication(file))
        .transpose()
}

fn read_publication(file: std::fs::File) -> Result<Receipt, String> {
    serde_json::from_slice(&receipt_bytes(file)?).map_err(|error| error.to_string())
}

fn receipt_bytes(file: std::fs::File) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    file.take((MAX_FRAME + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > MAX_FRAME {
        return Err("Final retained snapshot is oversized".into());
    }
    Ok(bytes)
}
/// Older helpers and daemons only see the exact receipt filenames.
fn open_publication(
    exact: &Path,
    #[cfg_attr(target_os = "linux", allow(unused_variables))] spared_extension: &str,
) -> Result<Option<(std::fs::File, PathBuf)>, String> {
    use crate::secure_file::open_existing_private_file_readonly as open;
    match open(exact) {
        Ok(file) => return Ok(Some((file, exact.to_path_buf()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    #[cfg(target_os = "macos")]
    {
        let spared = exact.with_extension(spared_extension);
        match open(&spared) {
            Ok(file) => return Ok(Some((file, spared))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(None)
}
fn validate_publication(
    receipt: &Receipt,
    identity: &ActorIdentity,
    proof: &HostSessionProof,
    source: &chat::Session,
) -> Result<(), String> {
    let provider = receipt.source.launch.provider;
    let installed_continuity = super::transport::retained_continuity(provider);
    let requires_uuid = super::transport::requires_uuid_session_id(provider);
    if identity.instance.is_nil()
        || &receipt.identity != identity
        || &receipt.proof != proof
        || receipt.source.id != identity.record.terminal
        || !super::transport::supports_retained_json_lines(provider)
        || provider != source.launch.provider
        || receipt.source.owned_codex_listener.is_some()
        || !((receipt.installed && receipt.source.native_continuity == installed_continuity)
            || receipt.source.native_continuity == chat::NativeContinuity::ReconnectOnly)
        || (requires_uuid
            && receipt
                .source
                .launch
                .session_id
                .as_ref()
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_err()))
        || (requires_uuid
            && receipt
                .confirmed_session
                .as_ref()
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_err()))
        || receipt
            .source
            .proof
            .as_ref()
            .is_none_or(|issued| issued.boot_id != proof.boot_id)
        || (source != &receipt.source && !receipt.previous_sources.contains(source))
        || !receipt.snapshot.exited
        || !execution_exit::identity_absent(&identity.record.root)?
    {
        return Err("Final retained snapshot belongs to another actor, source, attachment, or still-live provider".into());
    }
    Ok(())
}
/// Provider closure proves neither semantic retirement nor permission to start a replacement.
pub(super) fn close_proved(
    identity: &ActorIdentity,
    proof: &HostSessionProof,
    source: &chat::Session,
) -> Result<bool, String> {
    close_proved_with_scope(identity, proof, source, false)
}

pub(super) fn close_proved_with_scope(
    identity: &ActorIdentity,
    proof: &HostSessionProof,
    source: &chat::Session,
    require_exact: bool,
) -> Result<bool, String> {
    if !execution_exit::identity_absent(&identity.record.root)? {
        return Ok(false);
    }
    // The helper publishes after its provider exits. Until then, closure is
    // unproved rather than an error that would hide why the close failed.
    let Some(receipt) = read_receipt_if_published(&identity.record)? else {
        return Ok(false);
    };
    validate_publication(&receipt, identity, proof, source)?;
    #[cfg(target_os = "linux")]
    let _ = require_exact;
    #[cfg(target_os = "macos")]
    if require_exact && !receipt.detached_cleanup_proved {
        return Ok(false);
    }
    Ok(true)
}
/// Daemons of every version refuse a longer retirement, so this can't grow.
const MAX_RETIREMENT: usize = 256 * 1024;
#[derive(Serialize, Deserialize)]
struct Retirement {
    protocol: u32,
    semantic_acknowledged: bool,
    #[serde(flatten)]
    receipt: RetirementReceipt,
}
fn retirement_path(record: &Record) -> Result<PathBuf, String> {
    Ok(path(record)?.with_extension("retired"))
}
/// The retirement of an actor whose owner names it `current`, within the
/// length its readers accept. The oldest other aliases are left out when they
/// don't all fit: the final receipt lists every one, and readers take them
/// from there. An older daemon reads only those kept here.
fn retirement_bytes(
    receipt: RetirementReceipt,
    current: &chat::Session,
) -> Result<Vec<u8>, String> {
    let encode =
        |retirement: &Retirement| serde_json::to_vec(retirement).map_err(|error| error.to_string());
    let mut retirement = Retirement {
        protocol: PROTOCOL,
        semantic_acknowledged: true,
        receipt,
    };
    let mut bytes = encode(&retirement)?;
    let mut excess = bytes.len().saturating_sub(MAX_RETIREMENT);
    if excess > 0 {
        let mut kept = Vec::new();
        for alias in std::mem::take(&mut retirement.receipt.previous_sources) {
            if excess > 0 && &alias != current {
                let length = serde_json::to_vec(&alias)
                    .map_err(|error| error.to_string())?
                    .len();
                excess = excess.saturating_sub(length);
            } else {
                kept.push(alias);
            }
        }
        retirement.receipt.previous_sources = kept;
        bytes = encode(&retirement)?;
    }
    if bytes.len() > MAX_RETIREMENT {
        return Err("Retained semantic retirement proof is oversized".into());
    }
    Ok(bytes)
}
pub(super) fn publish_retirement(
    receipt: RetirementReceipt,
    current: &chat::Session,
) -> Result<(), String> {
    let path = retirement_path(&receipt.identity.record)?;
    #[cfg(target_os = "macos")]
    let path = if receipt.detached_cleanup_proved {
        path
    } else {
        path.with_extension("retired-spared")
    };
    save_at(&path, &retirement_bytes(receipt, current)?)
}
pub(super) fn retirement_proved(
    identity: &ActorIdentity,
    proof: &HostSessionProof,
) -> Result<bool, String> {
    retirement_proved_inner(&identity.record, proof, Some(identity))
}

#[cfg(test)]
pub(super) fn retirement_proved_for_record(
    record: &Record,
    proof: &HostSessionProof,
) -> Result<bool, String> {
    retirement_proved_inner(record, proof, None)
}

fn retirement_proved_inner(
    record: &Record,
    proof: &HostSessionProof,
    expected_identity: Option<&ActorIdentity>,
) -> Result<bool, String> {
    Ok(matches!(
        inspect_retirement_with_proof(
            record,
            proof,
            expected_identity,
            AttachmentProof::ExactCurrent
        )?,
        RetirementInspection::Verified(_)
    ))
}

enum AttachmentProof {
    ExactCurrent,
    SavedSameBoot,
}

pub(super) fn inspect_retirement(
    record: &Record,
    current: &HostSessionProof,
) -> Result<RetirementInspection, String> {
    inspect_retirement_with_proof(record, current, None, AttachmentProof::SavedSameBoot)
}

fn inspect_retirement_with_proof(
    record: &Record,
    current: &HostSessionProof,
    expected_identity: Option<&ActorIdentity>,
    authority: AttachmentProof,
) -> Result<RetirementInspection, String> {
    if !current.is_complete() || record.boot != current.boot_id {
        return Err(
            "Retained retirement inspection names another boot or incomplete current lease".into(),
        );
    }
    let _exit = match execution_exit::observe(&record.holder)? {
        execution_exit::Observation::Running { .. } => return Ok(RetirementInspection::Running),
        execution_exit::Observation::Exited(exit) => exit,
    };
    if !execution_exit::identity_absent(&record.root)? {
        return Ok(RetirementInspection::ExitedUnproved);
    }
    let Some((file, _)) = open_publication(&retirement_path(record)?, "retired-spared")? else {
        return Ok(RetirementInspection::ExitedUnproved);
    };
    let mut bytes = Vec::new();
    file.take((MAX_RETIREMENT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > MAX_RETIREMENT {
        return Err("Retained semantic retirement proof is oversized".into());
    }
    let mut saved: Retirement =
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    if saved.receipt.proof.boot_id != current.boot_id || !saved.receipt.proof.is_complete() {
        return Err(
            "Retained semantic retirement belongs to another boot or incomplete attachment".into(),
        );
    }
    // A live attachment requires its exact lease; a cold reader separately
    // authenticates the current lease and the receipt's historical lease.
    let proof = match authority {
        AttachmentProof::ExactCurrent => current,
        AttachmentProof::SavedSameBoot => &saved.receipt.proof,
    };
    validate_retirement(&saved, record, proof, expected_identity)?;
    let mut final_receipt = read_receipt(&saved.receipt.identity.record)?;
    validate_retired_publication(&final_receipt, &saved.receipt)?;
    if registry::retirement_pending(record).map_err(|error| error.to_string())? {
        return Ok(RetirementInspection::ExitedUnproved);
    }
    // The retirement may name only the newest aliases; see `retirement_bytes`.
    let kept = std::mem::replace(
        &mut saved.receipt.previous_sources,
        std::mem::take(&mut final_receipt.previous_sources),
    );
    for alias in kept {
        if !saved.receipt.previous_sources.contains(&alias) {
            saved.receipt.previous_sources.push(alias);
        }
    }
    Ok(RetirementInspection::Verified(VerifiedRetirement {
        receipt: Box::new(saved.receipt),
        claude_settings: final_receipt.claude_settings.take(),
        antigravity_settings: final_receipt.antigravity_settings.take().map(Box::new),
        queue_digest: final_receipt.queue_digest,
        queue_confirmed: final_receipt.queue_confirmed,
        queued_messages: final_receipt.final_queue(),
    }))
}

/// Retires a stale discovery record and non-listening socket left behind when
/// a helper died after publishing valid, cross-checked `.retired` and `.final`
/// receipts and before removing `{terminal}.json`.
///
/// Read-only inspection (`inspect_retirement`) never mutates disk and still
/// reports `ExitedUnproved` while discovery is pending. Active retirement,
/// reconciliation, and resume callers use this to clear a provably dead
/// helper's stale discovery record.
pub(super) fn retire_dead_discovery(
    record: &Record,
    current: &HostSessionProof,
    expected_identity: Option<&ActorIdentity>,
    exact_current: bool,
) -> Result<bool, String> {
    if !current.is_complete() || record.boot != current.boot_id {
        return Err(
            "Retained retirement inspection names another boot or incomplete current lease".into(),
        );
    }
    if record.application != crate::instance::APPLICATION_ID {
        return Ok(false);
    }
    let _exit = match execution_exit::observe(&record.holder)? {
        execution_exit::Observation::Running { .. } => return Ok(false),
        execution_exit::Observation::Exited(exit) => exit,
    };
    if record.holder.is_current() || !execution_exit::identity_absent(&record.root)? {
        return Ok(false);
    }
    if !registry::retirement_pending(record).map_err(|error| error.to_string())? {
        return Ok(false);
    }
    let Some((file, _)) = open_publication(&retirement_path(record)?, "retired-spared")? else {
        return Ok(false);
    };
    let mut bytes = Vec::new();
    file.take((MAX_RETIREMENT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > MAX_RETIREMENT {
        return Err("Retained semantic retirement proof is oversized".into());
    }
    let saved: Retirement = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    if saved.receipt.proof.boot_id != current.boot_id || !saved.receipt.proof.is_complete() {
        return Err(
            "Retained semantic retirement belongs to another boot or incomplete attachment".into(),
        );
    }
    let proof = if exact_current {
        current
    } else {
        &saved.receipt.proof
    };
    validate_retirement(&saved, record, proof, expected_identity)?;
    let final_receipt = read_receipt(&saved.receipt.identity.record)?;
    validate_retired_publication(&final_receipt, &saved.receipt)?;
    retire_stopped_discovery(record)?;
    Ok(true)
}

fn retire_stopped_discovery(record: &Record) -> Result<(), String> {
    retire_stopped_discovery_with_hook(record, || {})
}

fn retire_stopped_discovery_with_hook(
    record: &Record,
    before_probe: impl FnOnce(),
) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    enum SocketProbe {
        Live,
        Stopped,
        Failed(String),
    }

    let directory = registry::directory(Kind::Native)?;
    let socket = registry::socket(&directory, record.terminal);
    let owns_record =
        || registry::execution_record(&socket).map(|current| current.as_ref() == Some(record));
    if !owns_record().map_err(|error| error.to_string())? {
        return Ok(());
    }
    // A successor binds before publishing its record. Verify the endpoint is
    // not listening before unlinking it, and remove the record only afterward.
    match std::fs::symlink_metadata(&socket) {
        Ok(entry) => {
            before_probe();
            let (socket_device, socket_inode) = (entry.dev(), entry.ino());
            let probe = registry::with_socket_address(&socket, move |address| {
                match crate::agent::observe::socket::connect(address, socket_device, socket_inode) {
                    Ok(_) => Ok(SocketProbe::Live),
                    Err(error) if error.not_listening => Ok(SocketProbe::Stopped),
                    Err(error) => Ok(SocketProbe::Failed(String::from(error))),
                }
            })
            .map_err(|error| error.to_string())?;
            let unlink_socket = match probe {
                SocketProbe::Live => {
                    return Err(
                        "A native holder still serves this endpoint; discovery was retained".into(),
                    );
                }
                SocketProbe::Stopped => true,
                SocketProbe::Failed(message) => {
                    if !owns_record().map_err(|error| error.to_string())? {
                        return Ok(());
                    }
                    match std::fs::symlink_metadata(&socket) {
                        Ok(current)
                            if current.dev() == socket_device && current.ino() == socket_inode =>
                        {
                            return Err(message);
                        }
                        Ok(_) => return Ok(()),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                        Err(error) => return Err(error.to_string()),
                    }
                }
            };
            if unlink_socket {
                if !owns_record().map_err(|error| error.to_string())? {
                    return Ok(());
                }
                match std::fs::symlink_metadata(&socket) {
                    Ok(current)
                        if current.dev() == socket_device && current.ino() == socket_inode =>
                    {
                        match std::fs::remove_file(&socket) {
                            Ok(()) => {}
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                            Err(error) => return Err(error.to_string()),
                        }
                    }
                    Ok(_) => return Ok(()),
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

fn validate_retirement(
    receipt: &Retirement,
    record: &Record,
    proof: &HostSessionProof,
    expected_identity: Option<&ActorIdentity>,
) -> Result<(), String> {
    let provider = receipt.receipt.source.launch.provider;
    let installed_continuity = super::transport::retained_continuity(provider);
    let requires_uuid = super::transport::requires_uuid_session_id(provider);
    if receipt.protocol != PROTOCOL
        || !receipt.semantic_acknowledged
        || receipt.receipt.identity.instance.is_nil()
        || &receipt.receipt.identity.record != record
        || expected_identity.is_some_and(|expected| expected != &receipt.receipt.identity)
        || &receipt.receipt.proof != proof
        || receipt.receipt.source.id != record.terminal
        || !super::transport::supports_retained_json_lines(provider)
        || !receipt.receipt.source.has_valid_native_continuity()
        || receipt.receipt.source.owned_codex_listener.is_some()
        || (requires_uuid
            && receipt
                .receipt
                .confirmed_session
                .as_ref()
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_err()))
        || receipt
            .receipt
            .source
            .launch
            .session_id
            .as_ref()
            .zip(receipt.receipt.confirmed_session.as_ref())
            .is_some_and(|(issued, confirmed)| issued != confirmed)
        || (requires_uuid
            && receipt
                .receipt
                .source
                .launch
                .session_id
                .as_ref()
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_err()))
        || !((receipt.receipt.installed
            && receipt.receipt.source.native_continuity == installed_continuity)
            || (!receipt.receipt.installed
                && receipt.receipt.source.native_continuity
                    == chat::NativeContinuity::ReconnectOnly))
        || receipt
            .receipt
            .source
            .proof
            .as_ref()
            .is_none_or(|source| !source.is_complete() || source.boot_id != proof.boot_id)
        || receipt
            .receipt
            .launch_account_scope
            .as_ref()
            .is_ok_and(|scope| scope.provider != provider || !scope.canonical_home.is_absolute())
    {
        return Err(
            "Retained semantic retirement receipt belongs to another actor or attachment".into(),
        );
    }
    Ok(())
}
fn validate_retired_publication(
    final_receipt: &Receipt,
    receipt: &RetirementReceipt,
) -> Result<(), String> {
    validate_publication(
        final_receipt,
        &receipt.identity,
        &receipt.proof,
        &receipt.source,
    )?;
    #[cfg(target_os = "macos")]
    if final_receipt.detached_cleanup_proved != receipt.detached_cleanup_proved {
        return Err("Retired helper changed its detached cleanup scope".into());
    }
    if final_receipt.installed != receipt.installed
        || final_receipt.launch_account_scope != receipt.launch_account_scope
        || final_receipt.confirmed_session != receipt.confirmed_session
        || final_receipt.paired_holder != receipt.paired_holder
        || receipt.previous_sources.iter().any(|source| {
            source != &final_receipt.source && !final_receipt.previous_sources.contains(source)
        })
    {
        return Err(
            "Retired helper changed its final captured account or confirmed session".into(),
        );
    }
    Ok(())
}
#[cfg(any(test, feature = "test-support"))]
pub fn retired_actor_receipt(
    record: &Record,
    current: &HostSessionProof,
) -> Result<Option<RetirementReceipt>, String> {
    match inspect_retirement(record, current)? {
        RetirementInspection::Verified(receipt) => Ok(Some(receipt.into_receipt())),
        RetirementInspection::Running | RetirementInspection::ExitedUnproved => Ok(None),
    }
}

/// What a committed retirement still needs from its final receipt.
///
/// A retry can still recover the queued inputs from this exact receipt. The
/// transcript and subagent frames only serve a lost reply before retirement.
fn retired_remnant(snapshot: &Snapshot) -> Snapshot {
    Snapshot {
        sampled_at: snapshot.sampled_at,
        generation: snapshot.generation,
        turn_generation: snapshot.turn_generation,
        finished_at: snapshot.finished_at,
        unknown_turn_stopped_by_reader: snapshot.unknown_turn_stopped_by_reader,
        detail: snapshot.detail.clone(),
        session_id: snapshot.session_id.clone(),
        native_continuity: snapshot.native_continuity.clone(),
        title: snapshot.title.clone(),
        error: snapshot.error.clone(),
        read_only_reason: snapshot.read_only_reason.clone(),
        queued_messages: snapshot.queued_messages.clone(),
        exited: snapshot.exited,
        ..Default::default()
    }
}

fn compact(receipt: &mut Receipt) -> bool {
    if receipt.compacted {
        return false;
    }
    receipt.snapshot = retired_remnant(&receipt.snapshot);
    receipt.newest = None;
    receipt.compacted = true;
    receipt.queue_retained = true;
    true
}

/// Shrinks the final receipt of an actor whose retirement is verified to
/// what its proof readers use, and returns how many bytes that released.
///
/// The proof remains available for same-boot resume. The caller must hold
/// the committed retirement, and the rewrite is atomic for concurrent readers.
pub(super) fn compact_retired(record: &Record, current: &HostSessionProof) -> Result<u64, String> {
    let Some((file, _)) = storage::open(record)? else {
        return Ok(0);
    };
    if read_publication(file)?.compacted
        || !matches!(
            inspect_retirement(record, current)?,
            RetirementInspection::Verified(_)
        )
    {
        return Ok(0);
    }
    let _gate = storage::edit(&path(record)?)?;
    let Some((file, path)) = storage::open(record)? else {
        return Ok(0);
    };
    let before = file.metadata().map_err(|error| error.to_string())?.len();
    let mut receipt = read_publication(file)?;
    if !compact(&mut receipt) {
        return Ok(0);
    }
    let bytes = serde_json::to_vec(&receipt).map_err(|error| error.to_string())?;
    storage::save(&path, &bytes)?;
    Ok(before.saturating_sub(bytes.len() as u64))
}

/// Deletes the receipts of a retired actor once the daemon collects its
/// ownership row, after which nothing reads them, and returns the bytes
/// released. The retirement goes first, so no reader finds one without the
/// final receipt it validates against; an actor whose retirement is already
/// gone is finishing an interrupted removal. The caller must hold the actor's
/// committed retirement and know that no saved pane names its allocation.
pub(super) fn remove_retired(record: &Record, current: &HostSessionProof) -> Result<u64, String> {
    let final_receipt = path(record)?;
    let _gate = storage::edit(&final_receipt)?;
    let disk = storage::disk_path(record, &final_receipt)?;
    let retirement = retirement_path(record)?;
    let retirements = [
        retirement.clone(),
        retirement.with_extension("retired-spared"),
    ];
    let mut present = false;
    for candidate in &retirements {
        present |= published_size(candidate)?.is_some();
    }
    if present {
        if !matches!(
            inspect_retirement(record, current)?,
            RetirementInspection::Verified(_)
        ) {
            return Err("Retained receipts are removed only after a verified retirement".into());
        }
    } else if record.boot != current.boot_id
        || matches!(
            execution_exit::observe(&record.holder)?,
            execution_exit::Observation::Running { .. }
        )
        || !execution_exit::identity_absent(&record.root)?
    {
        // Without its retirement, only the processes themselves show the
        // actor ended; one that may still run keeps what it published.
        return Err("Retained receipts are removed only after the actor ended".into());
    }
    let mut released = 0u64;
    for candidate in retirements
        .into_iter()
        .chain([recovery_path(record)?])
        .chain(
            disk.into_iter()
                .flat_map(|path| [path.with_extension("final-spared"), path]),
        )
        .chain([final_receipt.with_extension("final-spared"), final_receipt])
    {
        if let Some(size) = published_size(&candidate)? {
            match std::fs::remove_file(&candidate) {
                Ok(()) => released = released.saturating_add(size),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
        }
    }
    Ok(released)
}

fn published_size(path: &std::path::Path) -> Result<Option<u64>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata.len())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

/// Runtime receipts of actors that no helper or provider backs, for the
/// daemon's receipt collection tests. Each is published through the same
/// writers a helper uses, so every reader validates it as it would a real one.
#[cfg(any(test, feature = "test-support"))]
pub mod fixture {
    use super::*;

    /// How far an actor got toward a retirement its receipts can prove.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Stage {
        /// The helper is still running.
        Running,
        /// The helper ended, but its provider may still be running.
        ExitedUnproved,
        /// Both ended, but the helper's discovery record was never retired.
        DiscoveryPending,
        /// Both ended and the retirement is proved; the transcript is whole.
        Verified,
        /// As `Verified`, with the transcript already released.
        Compacted,
    }

    /// One published actor: its exact holder record and issued conversation.
    pub struct Actor {
        pub record: Record,
        pub source: chat::Session,
        pub final_receipt: PathBuf,
        pub retirement_receipt: PathBuf,
    }

    /// Publishes `stage`'s receipts for actor `instance` of the lease `proof`.
    ///
    /// `ended` is a process that has exited and been reaped; the calling
    /// process stands in for anything `stage` says is still running.
    pub fn publish(
        instance: uuid::Uuid,
        proof: &HostSessionProof,
        ended: &registry::Process,
        stage: Stage,
    ) -> Actor {
        let live = registry::Process::read(std::process::id() as i32).unwrap();
        let (holder, root) = match stage {
            Stage::Running => (live, ended.clone()),
            Stage::ExitedUnproved => (ended.clone(), live),
            Stage::DiscoveryPending | Stage::Verified | Stage::Compacted => {
                (ended.clone(), ended.clone())
            }
        };
        let mut build = registry::BuildIdentity::current(Kind::Native);
        build
            .capabilities
            .push(registry::RETAINED_CLAUDE_CAPABILITY.into());
        let terminal = crate::model::TerminalId::new();
        let identity = ActorIdentity {
            instance,
            record: Record {
                version: 4,
                build: Some(build),
                kind: Kind::Native,
                application: crate::instance::APPLICATION_ID.into(),
                boot: proof.boot_id.clone(),
                terminal,
                holder,
                root,
            },
        };
        let session = uuid::Uuid::new_v4().to_string();
        let mut source = super::super::transport::fixture_source();
        source.id = terminal;
        source.proof = Some(proof.clone());
        source.launch.session_id = Some(session.clone());
        source.native_continuity =
            chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL };
        let directory = registry::directory(Kind::Native).unwrap();
        std::fs::create_dir_all(&directory).unwrap();
        let snapshot = Snapshot {
            exited: true,
            session_id: Some(session.clone()),
            title: Some("A retired conversation".into()),
            items: vec![std::sync::Arc::new(chat::Item {
                started_at: None,
                id: "answer".into(),
                role: chat::Role::Assistant,
                content: chat::ItemContent::Text {
                    text: "a long final answer ".repeat(512),
                    thinking: false,
                    phase: Default::default(),
                },
                at: None,
            })],
            ..Default::default()
        };
        let scope: Result<&crate::account::scope::LaunchAccountScope, &str> =
            Err("fixture has no account scope");
        save(
            true,
            &identity,
            proof,
            &source,
            &[],
            None,
            scope,
            Some(&session),
            &snapshot,
            None,
            None,
            false,
            None,
            None,
            #[cfg(target_os = "macos")]
            true,
        )
        .unwrap();
        publish_retirement(
            RetirementReceipt {
                #[cfg(target_os = "macos")]
                detached_cleanup_proved: true,
                installed: true,
                identity: identity.clone(),
                proof: proof.clone(),
                source: source.clone(),
                previous_sources: Vec::new(),
                launch_account_scope: scope.cloned().map_err(str::to_owned),
                confirmed_session: Some(session),
                paired_holder: None,
            },
            &source,
        )
        .unwrap();
        if stage == Stage::DiscoveryPending {
            identity.record.create(&directory).unwrap();
        }
        let expected = match stage {
            Stage::Running => "Running",
            Stage::ExitedUnproved | Stage::DiscoveryPending => "ExitedUnproved",
            Stage::Verified | Stage::Compacted => "Verified",
        };
        let actual = match inspect_retirement(&identity.record, proof).unwrap() {
            RetirementInspection::Running => "Running",
            RetirementInspection::ExitedUnproved => "ExitedUnproved",
            RetirementInspection::Verified(_) => "Verified",
        };
        assert_eq!(actual, expected, "{stage:?} receipts inspect as {actual}");
        if stage == Stage::Compacted {
            assert!(compact_retired(&identity.record, proof).unwrap() > 0);
        }
        Actor {
            final_receipt: storage::open(&identity.record).unwrap().unwrap().1,
            retirement_receipt: retirement_path(&identity.record).unwrap(),
            record: identity.record,
            source,
        }
    }

    pub fn recover_lost_close(
        instance: uuid::Uuid,
        actor: &Actor,
        proof: &HostSessionProof,
    ) -> Result<Snapshot, String> {
        let identity = ActorIdentity {
            instance,
            record: actor.record.clone(),
        };
        if !close_proved(&identity, proof, &actor.source)? {
            return Err("Final publication is missing".into());
        }
        read(&identity, proof, &actor.source).map(|(snapshot, _)| snapshot)
    }

    /// Whether the final receipt at `path` was compacted.
    pub fn compacted(path: &std::path::Path) -> bool {
        let receipt: Receipt = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        receipt.compacted
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn reaped_process() -> registry::Process {
        struct Owner(std::process::Child);
        impl Drop for Owner {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut child = Owner(
            std::process::Command::new("/bin/cat")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        );
        let identity = registry::Process::read(child.0.id() as i32).unwrap();
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        identity
    }

    #[test]
    fn final_close_proof_requires_exact_source_attachment_and_dead_provider() {
        let actor = RemoteActor::fixture();
        let mut identity = actor.identity();
        let proof = actor.proof();
        let mut source = super::super::transport::fixture_source();
        source.id = identity.record.terminal;
        source.proof = Some(proof.clone());
        let live = Receipt {
            installed: true,
            identity: identity.clone(),
            proof: proof.clone(),
            source: source.clone(),
            previous_sources: Vec::new(),
            paired_holder: None,
            launch_account_scope: Err("fixture".into()),
            confirmed_session: None,
            snapshot: Snapshot {
                exited: true,
                ..Default::default()
            },
            #[cfg(target_os = "macos")]
            detached_cleanup_proved: false,
            compacted: false,
            queue_retained: false,
            queue_digest: None,
            queue_confirmed: false,
            newest: None,
            claude_settings: None,
            antigravity_settings: None,
        };
        assert!(validate_publication(&live, &identity, &proof, &source).is_err());
        identity.record.root = reaped_process();
        let mut receipt = Receipt {
            installed: true,
            identity: identity.clone(),
            ..live
        };
        assert!(validate_publication(&receipt, &identity, &proof, &source).is_ok());
        let mut changed_source = source.clone();
        changed_source
            .launch
            .recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), "/another-account".into());
        assert!(validate_publication(&receipt, &identity, &proof, &changed_source).is_err());
        let mut changed_proof = proof.clone();
        changed_proof.host_incarnation = crate::model::HostIncarnation::new("another-daemon");
        assert!(validate_publication(&receipt, &identity, &changed_proof, &source).is_err());
        let mut malformed = serde_json::to_value(&receipt).unwrap();
        malformed["source"]["launch"]["session_id"] = serde_json::json!("not-a-uuid");
        let malformed: Receipt = serde_json::from_value(malformed).unwrap();
        assert!(validate_publication(&malformed, &identity, &proof, &malformed.source).is_err());
        let mut contradictory = serde_json::to_value(&receipt).unwrap();
        contradictory["installed"] = serde_json::json!(false);
        contradictory["source"]["native_continuity"] =
            serde_json::to_value(chat::NativeContinuity::RetainedClaudeActor {
                protocol: PROTOCOL,
            })
            .unwrap();
        let contradictory: Receipt = serde_json::from_value(contradictory).unwrap();
        assert!(
            validate_publication(&contradictory, &identity, &proof, &contradictory.source).is_err()
        );
        // The newest messages are published where there is room, and the
        // window readers shared always.
        let message = |text: String| {
            std::sync::Arc::new(chat::Item {
                started_at: None,
                id: "message".into(),
                role: chat::Role::Assistant,
                content: chat::ItemContent::Text {
                    text,
                    thinking: false,
                    phase: Default::default(),
                },
                at: None,
            })
        };
        receipt.snapshot.items = vec![message("shared".into())];
        for (bytes, fits) in [(1024, true), (MAX_WITH_NEWEST, false)] {
            receipt.newest = Some(Newest::of(Snapshot {
                items: vec![message("x".repeat(bytes))],
                ..Default::default()
            }));
            let published: Receipt = serde_json::from_slice(&receipt.published().unwrap()).unwrap();
            assert_eq!(published.newest.is_some(), fits);
            assert_eq!(published.newest, receipt.newest);
            assert_eq!(published.snapshot.items, receipt.snapshot.items);
        }
        receipt.snapshot.exited = false;
        assert!(validate_publication(&receipt, &identity, &proof, &source).is_err());
    }
    #[test]
    fn an_unpublished_final_snapshot_leaves_close_unproved() {
        let actor = RemoteActor::fixture();
        let mut identity = actor.identity();
        identity.record.root = reaped_process();
        let proof = actor.proof();
        let mut source = super::super::transport::fixture_source();
        source.id = identity.record.terminal;
        source.proof = Some(proof.clone());
        assert_eq!(close_proved(&identity, &proof, &source), Ok(false));
        assert!(read(&identity, &proof, &source).is_err());
    }
    #[test]
    fn retirement_cross_checks_final_tuple_without_reopening_a_removed_account_home() {
        use std::os::unix::fs::MetadataExt;
        let home = tempfile::tempdir_in("/var/tmp").unwrap();
        let metadata = home.path().metadata().unwrap();
        let scope = crate::account::scope::LaunchAccountScope {
            provider: crate::agent::Provider::Claude,
            canonical_home: home.path().to_owned(),
            device: metadata.dev(),
            inode: metadata.ino(),
            registered_id: None,
            purge_ids: Vec::new(),
        };
        let actor = RemoteActor::fixture();
        let mut identity = actor.identity();
        identity.record.root = reaped_process();
        identity.record.holder = reaped_process();
        let proof = actor.proof();
        let mut source = super::super::transport::fixture_source();
        source.id = identity.record.terminal;
        source.proof = Some(proof.clone());
        source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        source.native_continuity =
            chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL };
        let final_receipt = Receipt {
            installed: true,
            identity: identity.clone(),
            proof: proof.clone(),
            source: source.clone(),
            previous_sources: Vec::new(),
            paired_holder: None,
            launch_account_scope: Ok(scope.clone()),
            confirmed_session: None,
            snapshot: Snapshot {
                session_id: source.launch.session_id.clone(),
                exited: true,
                ..Default::default()
            },
            #[cfg(target_os = "macos")]
            detached_cleanup_proved: true,
            compacted: false,
            queue_retained: false,
            queue_digest: None,
            queue_confirmed: false,
            newest: None,
            claude_settings: None,
            antigravity_settings: None,
        };
        let make = || RetirementReceipt {
            #[cfg(target_os = "macos")]
            detached_cleanup_proved: true,
            installed: true,
            identity: identity.clone(),
            proof: proof.clone(),
            source: source.clone(),
            previous_sources: Vec::new(),
            launch_account_scope: Ok(scope.clone()),
            confirmed_session: None,
            paired_holder: None,
        };
        drop(home);
        assert!(!scope.canonical_home.exists());
        assert!(validate_retired_publication(&final_receipt, &make()).is_ok());
        let mut contradictory = make();
        contradictory.installed = false;
        assert!(
            validate_retired_publication(&final_receipt, &contradictory).is_err(),
            "the final and retired receipts must seal the same installation state"
        );
        assert!(final_receipt.snapshot.session_id.is_some());
        assert!(
            make().confirmed_session.is_none(),
            "issued identity is not provider confirmation"
        );
        let mut changed = make();
        changed.launch_account_scope.as_mut().unwrap().inode += 1;
        assert!(validate_retired_publication(&final_receipt, &changed).is_err());
        let mut changed = make();
        changed.identity.instance = uuid::Uuid::new_v4();
        assert!(validate_retired_publication(&final_receipt, &changed).is_err());
        let mut changed = make();
        changed.proof.host_incarnation = crate::model::HostIncarnation::new("another-attachment");
        assert!(validate_retired_publication(&final_receipt, &changed).is_err());
        let mut changed = make();
        changed.paired_holder = Some(identity.record.clone());
        assert!(validate_retired_publication(&final_receipt, &changed).is_err());
        let mut changed = make();
        changed.confirmed_session = Some(uuid::Uuid::new_v4().to_string());
        assert!(validate_retired_publication(&final_receipt, &changed).is_err());
        let mut changed = make();
        let mut foreign = source;
        foreign
            .launch
            .recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), "/another-home".into());
        changed.previous_sources.push(foreign);
        assert!(validate_retired_publication(&final_receipt, &changed).is_err());
    }
    #[test]
    fn a_compacted_retired_receipt_still_proves_retirement_but_is_no_transcript() {
        let actor = RemoteActor::fixture();
        let mut identity = actor.identity();
        identity.record.root = reaped_process();
        identity.record.holder = reaped_process();
        let proof = actor.proof();
        let mut source = super::super::transport::fixture_source();
        source.id = identity.record.terminal;
        source.proof = Some(proof.clone());
        source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        let item = std::sync::Arc::new(chat::Item {
            started_at: None,
            id: "answer".into(),
            role: chat::Role::Assistant,
            content: chat::ItemContent::Text {
                text: "a long final answer".repeat(64),
                thinking: false,
                phase: Default::default(),
            },
            at: None,
        });
        let mut receipt = Receipt {
            installed: true,
            identity: identity.clone(),
            proof: proof.clone(),
            source: source.clone(),
            previous_sources: Vec::new(),
            paired_holder: None,
            launch_account_scope: Err("fixture".into()),
            confirmed_session: None,
            snapshot: Snapshot {
                session_id: source.launch.session_id.clone(),
                generation: 9,
                title: Some("final".into()),
                exited: true,
                items: vec![item; 64],
                ..Default::default()
            },
            #[cfg(target_os = "macos")]
            detached_cleanup_proved: true,
            compacted: false,
            queue_retained: false,
            queue_digest: None,
            queue_confirmed: false,
            newest: None,
            claude_settings: None,
            antigravity_settings: None,
        };
        let retired = RetirementReceipt {
            #[cfg(target_os = "macos")]
            detached_cleanup_proved: true,
            installed: true,
            identity: identity.clone(),
            proof: proof.clone(),
            source: source.clone(),
            previous_sources: Vec::new(),
            launch_account_scope: Err("fixture".into()),
            confirmed_session: None,
            paired_holder: None,
        };
        let full = serde_json::to_vec(&receipt).unwrap();
        assert!(compact(&mut receipt));
        assert!(!compact(&mut receipt), "compaction happens once");
        let reduced = serde_json::to_vec(&receipt).unwrap();
        assert!(reduced.len() < full.len());
        assert!(receipt.snapshot.items.is_empty());
        assert_eq!(receipt.snapshot.generation, 9);
        assert_eq!(receipt.snapshot.title.as_deref(), Some("final"));
        assert_eq!(receipt.snapshot.session_id, source.launch.session_id);

        let reread: Receipt = serde_json::from_slice(&reduced).unwrap();
        assert!(reread.compacted);
        assert!(validate_publication(&reread, &identity, &proof, &source).is_ok());
        assert!(validate_retired_publication(&reread, &retired).is_ok());
        assert_eq!(reread.final_queue(), Some(Vec::new()));
        let mut previously_compacted =
            serde_json::from_slice::<serde_json::Value>(&reduced).unwrap();
        previously_compacted
            .as_object_mut()
            .unwrap()
            .remove("queue_retained");
        let previously_compacted: Receipt = serde_json::from_value(previously_compacted).unwrap();
        assert!(validate_retired_publication(&previously_compacted, &retired).is_ok());
        assert_eq!(previously_compacted.final_queue(), None);

        // An older daemon reads the same bytes as an ordinary exited receipt,
        // which is all its retirement checks look at.
        let mut older = serde_json::from_slice::<serde_json::Value>(&reduced).unwrap();
        assert_eq!(
            older.as_object_mut().unwrap().remove("compacted"),
            Some(true.into())
        );
        let older: Receipt = serde_json::from_value(older).unwrap();
        assert!(validate_retired_publication(&older, &retired).is_ok());
        // A receipt written before this field existed is not compacted.
        let legacy = serde_json::from_slice::<Receipt>(&full).unwrap();
        assert!(!legacy.compacted);
    }

    #[test]
    fn cold_retirement_validation_uses_exact_saved_record_and_proof_without_inventing_actor_id() {
        let actor = RemoteActor::fixture();
        let identity = actor.identity();
        let proof = actor.proof();
        let mut source = super::super::transport::fixture_source();
        source.id = identity.record.terminal;
        source.proof = Some(proof.clone());
        source.native_continuity =
            chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL };
        let make = || Retirement {
            protocol: PROTOCOL,
            semantic_acknowledged: true,
            receipt: RetirementReceipt {
                #[cfg(target_os = "macos")]
                detached_cleanup_proved: true,
                installed: true,
                identity: identity.clone(),
                proof: proof.clone(),
                source: source.clone(),
                previous_sources: Vec::new(),
                launch_account_scope: Err("fixture".into()),
                confirmed_session: None,
                paired_holder: None,
            },
        };
        assert!(validate_retirement(&make(), &identity.record, &proof, None).is_ok());
        let mut uninstalled = make();
        uninstalled.receipt.installed = false;
        assert!(
            validate_retirement(&uninstalled, &identity.record, &proof, None).is_err(),
            "uninstalled evidence cannot claim installed continuity"
        );
        uninstalled.receipt.source.native_continuity = chat::NativeContinuity::ReconnectOnly;
        assert!(validate_retirement(&uninstalled, &identity.record, &proof, None).is_ok());
        let mut malformed = serde_json::to_value(&uninstalled).unwrap();
        malformed["source"]["launch"]["session_id"] = serde_json::json!("not-a-uuid");
        let malformed: Retirement = serde_json::from_value(malformed).unwrap();
        assert!(validate_retirement(&malformed, &identity.record, &proof, None).is_err());
        let mut wrong_surface = serde_json::to_value(&uninstalled).unwrap();
        wrong_surface["source"]["owned_codex_listener"] = serde_json::json!({
            "socket": "/fixture/foreign-codex.sock", "allocator": proof,
        });
        let wrong_surface: Retirement = serde_json::from_value(wrong_surface).unwrap();
        assert!(validate_retirement(&wrong_surface, &identity.record, &proof, None).is_err());
        uninstalled.receipt.installed = true;
        assert!(
            validate_retirement(&uninstalled, &identity.record, &proof, None).is_err(),
            "installed evidence cannot accept raw cleanup continuity"
        );
        let mut legacy = serde_json::to_value(make()).unwrap();
        assert!(
            legacy.get("installed").is_none(),
            "installed receipt keeps the legacy wire shape"
        );
        legacy.as_object_mut().unwrap().remove("installed");
        let legacy: Retirement = serde_json::from_value(legacy).unwrap();
        assert!(legacy.receipt.installed);
        validate_retirement(&legacy, &identity.record, &proof, None).unwrap();
        let mut changed = make();
        changed.receipt.identity.record.holder.start += 1;
        assert!(validate_retirement(&changed, &identity.record, &proof, None).is_err());
        let mut changed = make();
        changed.receipt.proof.host_incarnation =
            crate::model::HostIncarnation::new("another-attachment");
        assert!(validate_retirement(&changed, &identity.record, &proof, None).is_err());
        let mut changed = make();
        changed.semantic_acknowledged = false;
        assert!(validate_retirement(&changed, &identity.record, &proof, None).is_err());
        let mut changed = make();
        changed.protocol += 1;
        assert!(validate_retirement(&changed, &identity.record, &proof, None).is_err());
        let mut changed = make();
        changed.receipt.identity.instance = uuid::Uuid::nil();
        assert!(validate_retirement(&changed, &identity.record, &proof, None).is_err());
        let mut expected = identity.clone();
        expected.instance = uuid::Uuid::new_v4();
        assert!(validate_retirement(&make(), &identity.record, &proof, Some(&expected)).is_err());
    }

    #[test]
    fn external_unreaped_helper_requires_joined_retirement_without_consuming_parent_custody() {
        use std::{
            io::{BufRead, BufReader},
            process::{Child, Command, Stdio},
            time::{Duration, Instant},
        };
        const EXACT: &str = "chat::runtime::retained_actor::final_snapshot::tests::external_unreaped_helper_requires_joined_retirement_without_consuming_parent_custody";
        const ROOT: &str = "CAGENTS_EXECUTION_EXIT_READER_FIXTURE";
        if std::env::var_os(ROOT).is_none() {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", EXACT, "--nocapture"])
                .env_clear()
                .env(ROOT, directory.path())
                .env("HOME", directory.path())
                .env("XDG_RUNTIME_DIR", directory.path())
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "isolated retirement reader failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
        use std::os::unix::fs::MetadataExt;
        let home = root.join("account");
        std::fs::create_dir(&home).unwrap();
        let metadata = std::fs::metadata(&home).unwrap();
        let captured = crate::account::scope::LaunchAccountScope {
            provider: crate::agent::Provider::Claude,
            canonical_home: home,
            device: metadata.dev(),
            inode: metadata.ino(),
            registered_id: None,
            purge_ids: Vec::new(),
        };
        let gate = root.join("exit-helper");
        struct Parent {
            child: Child,
            gate: PathBuf,
        }
        impl Drop for Parent {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.gate, b"exit");
                drop(self.child.stdin.take());
                let _ = self.child.wait();
            }
        }
        // The simulated helper is an unreaped grandchild: this reader cannot
        // wait for it. Its actual parent keeps custody until stdin closes.
        let script = r#"import os,sys,time
pid=os.fork()
if pid==0:
 for _ in range(2000):
  if os.path.exists(sys.argv[1]): break
  time.sleep(.005)
 os._exit(73)
print(pid,flush=True)
sys.stdin.readline()
os.waitpid(pid,0)
"#;
        let mut parent = Parent {
            child: Command::new("/usr/bin/python3")
                .args(["-c", script])
                .arg(&gate)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
            gate: gate.clone(),
        };
        let mut line = String::new();
        BufReader::new(parent.child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let helper = registry::Process::read(line.trim().parse().unwrap()).unwrap();
        let actor = RemoteActor::fixture();
        let mut identity = actor.identity();
        identity.record.holder = helper.clone();
        identity.record.root = reaped_process();
        let proof = actor.proof();
        let mut source = super::super::transport::fixture_source();
        source.id = identity.record.terminal;
        source.proof = Some(proof.clone());
        source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        source.native_continuity =
            chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL };
        std::fs::create_dir_all(registry::directory(Kind::Native).unwrap()).unwrap();
        let text = "A final follow-up with λ and notes\n".repeat(700);
        let preview = chat::QueuedMessage::new("held-follow-up".into(), text.clone());
        assert!(!preview.editable);
        let queued = chat::QueuedMessage {
            text,
            editable: true,
            delivery: chat::QueueDelivery::NextStep,
            ..preview.clone()
        };
        let recovery_digest =
            save_recovery_queue(&identity.record, std::slice::from_ref(&queued)).unwrap();
        let snapshot = Snapshot {
            exited: true,
            queued_messages: vec![preview],
            session_id: source.launch.session_id.clone(),
            items: vec![std::sync::Arc::new(chat::Item {
                started_at: None,
                id: "answer".into(),
                role: chat::Role::Assistant,
                content: chat::ItemContent::Text {
                    text: "a long final answer".repeat(64),
                    thinking: false,
                    phase: Default::default(),
                },
                at: None,
            })],
            ..Default::default()
        };
        #[cfg(target_os = "macos")]
        {
            save(
                true,
                &identity,
                &proof,
                &source,
                &[],
                None,
                Err("fixture unknown account"),
                source.launch.session_id.as_deref(),
                &snapshot,
                None,
                None,
                false,
                None,
                None,
                false,
            )
            .unwrap();
            let legacy_path = path(&identity.record).unwrap();
            assert!(!legacy_path.exists());
            assert!(close_proved(&identity, &proof, &source).unwrap());
            assert!(!close_proved_with_scope(&identity, &proof, &source, true).unwrap());
            std::fs::remove_file(legacy_path.with_extension("final-spared")).unwrap();
        }
        save(
            true,
            &identity,
            &proof,
            &source,
            &[],
            None,
            Ok(&captured),
            source.launch.session_id.as_deref(),
            &snapshot,
            None,
            Some(recovery_digest),
            false,
            None,
            None,
            #[cfg(target_os = "macos")]
            true,
        )
        .unwrap();
        let receipt = RetirementReceipt {
            #[cfg(target_os = "macos")]
            detached_cleanup_proved: true,
            installed: true,
            identity: identity.clone(),
            proof: proof.clone(),
            source: source.clone(),
            previous_sources: Vec::new(),
            launch_account_scope: Ok(captured.clone()),
            confirmed_session: source.launch.session_id.clone(),
            paired_holder: None,
        };
        publish_retirement(receipt.clone(), &source).unwrap();
        assert!(matches!(
            inspect_retirement(&identity.record, &proof).unwrap(),
            RetirementInspection::Running
        ));
        let whole = std::fs::read(path(&identity.record).unwrap()).unwrap();
        assert_eq!(
            compact_retired(&identity.record, &proof).unwrap(),
            0,
            "a running helper's transcript is never released"
        );
        assert_eq!(
            std::fs::read(path(&identity.record).unwrap()).unwrap(),
            whole
        );
        std::fs::write(&gate, b"exit").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while matches!(
            execution_exit::observe(&helper).unwrap(),
            execution_exit::Observation::Running { .. }
        ) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            helper.is_current(),
            "the external parent must still own its unreaped child's status"
        );
        assert!(matches!(
            inspect_retirement(&identity.record, &proof).unwrap(),
            RetirementInspection::Verified(_)
        ));
        assert!(retirement_proved(&identity, &proof).unwrap());
        assert!(
            retired_actor_receipt(&identity.record, &proof)
                .unwrap()
                .is_some()
        );
        let mut live_provider = identity.record.clone();
        live_provider.root = registry::Process::read(std::process::id() as i32).unwrap();
        assert_eq!(
            compact_retired(&live_provider, &proof).unwrap(),
            0,
            "a retirement whose provider may still run is not proved"
        );
        assert_eq!(
            std::fs::read(path(&identity.record).unwrap()).unwrap(),
            whole
        );
        assert!(read(&identity, &proof, &source).is_ok());
        assert!(compact_retired(&identity.record, &proof).unwrap() > 0);
        assert_eq!(compact_retired(&identity.record, &proof).unwrap(), 0);
        assert!(
            read(&identity, &proof, &source).is_err(),
            "a released transcript is never served as the actor's final state"
        );
        // The first resume can lose its response after the actor is gone and
        // compaction ran. A retry still has precisely the issued final queue.
        for _ in 0..2 {
            let RetirementInspection::Verified(retired) =
                inspect_retirement(&identity.record, &proof).unwrap()
            else {
                panic!("the retired provider's queue must remain recoverable");
            };
            assert_eq!(
                retired.queue_for(&source),
                Some(chat::ExitedQueue {
                    messages: vec![queued.clone()],
                    account_scope: Some(captured.queue_fingerprint()),
                    confirmed_session: source.launch.session_id.clone(),
                })
            );
            let mut different_source = source.clone();
            different_source
                .launch
                .recipe
                .arguments
                .push("--other-pane".into());
            assert_eq!(retired.queue_for(&different_source), None);
        }
        save_at(&recovery_path(&identity.record).unwrap(), b"wrong body").unwrap();
        let RetirementInspection::Verified(retired) =
            inspect_retirement(&identity.record, &proof).unwrap()
        else {
            panic!("damaged queue data cannot revoke a separate retirement proof");
        };
        assert_eq!(retired.queue_for(&source), None);
        assert!(retirement_proved(&identity, &proof).unwrap());
        assert!(
            retired_actor_receipt(&identity.record, &proof)
                .unwrap()
                .is_some()
        );
        let mut successor = proof.clone();
        successor.host_incarnation = crate::model::HostIncarnation::new("successor");
        assert!(
            retirement_proved_for_record(&identity.record, &successor).is_err(),
            "strict attachment reader must not adopt historical proof"
        );
        assert!(
            matches!(
                inspect_retirement(&identity.record, &successor).unwrap(),
                RetirementInspection::Verified(_)
            ),
            "cold current-lease reader may validate same-boot historical proof"
        );
        let mut other_boot = proof.clone();
        other_boot.boot_id = crate::model::BootId::new("another-boot");
        assert!(inspect_retirement(&identity.record, &other_boot).is_err());
        let mut foreign_boot_record = identity.record.clone();
        foreign_boot_record.boot = other_boot.boot_id.clone();
        assert!(inspect_retirement(&foreign_boot_record, &proof).is_err());
        let mut foreign = identity.clone();
        foreign.instance = uuid::Uuid::new_v4();
        assert!(retirement_proved(&foreign, &proof).is_err());
        identity
            .record
            .create(&registry::directory(Kind::Native).unwrap())
            .unwrap();
        assert!(matches!(
            inspect_retirement(&identity.record, &proof).unwrap(),
            RetirementInspection::ExitedUnproved
        ));
        identity
            .record
            .remove_record(&registry::directory(Kind::Native).unwrap())
            .unwrap();
        let mut unacked = Retirement {
            protocol: PROTOCOL,
            semantic_acknowledged: false,
            receipt: receipt.clone(),
        };
        save_at(
            &retirement_path(&identity.record).unwrap(),
            &serde_json::to_vec(&unacked).unwrap(),
        )
        .unwrap();
        assert!(inspect_retirement(&identity.record, &proof).is_err());
        unacked.semantic_acknowledged = true;
        unacked.receipt.identity.record.holder.start += 1;
        save_at(
            &retirement_path(&identity.record).unwrap(),
            &serde_json::to_vec(&unacked).unwrap(),
        )
        .unwrap();
        assert!(inspect_retirement(&identity.record, &proof).is_err());
        publish_retirement(receipt, &source).unwrap();
        let mut invalid_provider = identity.record.clone();
        invalid_provider.root.pid = -1;
        assert!(inspect_retirement(&invalid_provider, &proof).is_err());
        invalid_provider.root = identity.record.root.clone();
        invalid_provider.root.start = 0;
        assert!(inspect_retirement(&invalid_provider, &proof).is_err());
        assert!(matches!(
            inspect_retirement(&live_provider, &proof).unwrap(),
            RetirementInspection::ExitedUnproved
        ));
        std::fs::remove_file(retirement_path(&identity.record).unwrap()).unwrap();
        assert!(matches!(
            inspect_retirement(&identity.record, &proof).unwrap(),
            RetirementInspection::ExitedUnproved
        ));
        assert!(
            helper.is_current(),
            "no receipt reader may reap another parent's child"
        );
        drop(parent);
        assert!(!helper.is_current());
    }

    #[test]
    fn a_retirement_with_more_aliases_than_fit_is_still_proved_with_all_of_them() {
        const EXACT: &str = "chat::runtime::retained_actor::final_snapshot::tests::a_retirement_with_more_aliases_than_fit_is_still_proved_with_all_of_them";
        const ROOT: &str = "CAGENTS_RETIREMENT_ALIASES_FIXTURE";
        if std::env::var_os(ROOT).is_none() {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", EXACT, "--nocapture"])
                .env_clear()
                .env(ROOT, directory.path())
                .env("HOME", directory.path())
                .env("XDG_RUNTIME_DIR", directory.path())
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "isolated retirement failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let actor = RemoteActor::fixture();
        let mut identity = actor.identity();
        identity.record.holder = reaped_process();
        identity.record.root = reaped_process();
        let proof = actor.proof();
        let mut source = super::super::transport::fixture_source();
        source.id = identity.record.terminal;
        source.proof = Some(proof.clone());
        source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        source.native_continuity =
            chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL };
        // One alias per daemon that owned the chat. The current descriptor
        // comes first, where only its name can save it.
        let mut current = source.clone();
        current.native_continuity = chat::NativeContinuity::ReconnectOnly;
        let mut aliases = vec![current.clone()];
        for daemon in 0..400 {
            let mut alias = source.clone();
            let mut issued = proof.clone();
            issued.host_incarnation =
                crate::model::HostIncarnation::new(format!("daemon-{daemon}"));
            alias.proof = Some(issued);
            alias.launch.recipe.arguments = vec!["x".repeat(1024)];
            aliases.push(alias);
        }
        assert!(serde_json::to_vec(&aliases).unwrap().len() > MAX_RETIREMENT);
        std::fs::create_dir_all(registry::directory(Kind::Native).unwrap()).unwrap();
        save(
            true,
            &identity,
            &proof,
            &source,
            &aliases,
            None,
            Err("fixture unknown account"),
            None,
            &Snapshot {
                exited: true,
                ..Default::default()
            },
            None,
            None,
            false,
            None,
            None,
            #[cfg(target_os = "macos")]
            true,
        )
        .unwrap();
        publish_retirement(
            RetirementReceipt {
                #[cfg(target_os = "macos")]
                detached_cleanup_proved: true,
                installed: true,
                identity: identity.clone(),
                proof: proof.clone(),
                source: source.clone(),
                previous_sources: aliases.clone(),
                launch_account_scope: Err("fixture unknown account".into()),
                confirmed_session: None,
                paired_holder: None,
            },
            &current,
        )
        .unwrap();

        // An older daemon reads this file alone, and only up to this length.
        let written = std::fs::read(retirement_path(&identity.record).unwrap()).unwrap();
        assert!(written.len() <= MAX_RETIREMENT);
        let older: Retirement = serde_json::from_slice(&written).unwrap();
        assert!(validate_retirement(&older, &identity.record, &proof, Some(&identity)).is_ok());
        assert!(older.receipt.previous_sources.contains(&current));
        assert!(older.receipt.previous_sources.contains(&aliases[400]));
        assert!(!older.receipt.previous_sources.contains(&aliases[1]));

        let RetirementInspection::Verified(retired) =
            inspect_retirement(&identity.record, &proof).unwrap()
        else {
            panic!("the retirement must be proved");
        };
        assert_eq!(retired.receipt().previous_sources, aliases);
    }

    #[test]
    fn still_running_helper_cannot_become_retired_from_a_read_only_request() {
        let actor = RemoteActor::fixture();
        let identity = actor.identity();
        assert!(identity.record.holder.is_current());
        // This returns before any global registry path is opened. A live
        // helper's PID/start identity is never interpreted as cleanup proof.
        assert!(!retirement_proved_for_record(&identity.record, &actor.proof()).unwrap());
    }

    #[test]
    fn final_publication_is_private_and_bound_to_the_exact_actor() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let path = directory.path().join("final");
        let actor = RemoteActor::fixture();
        let identity = actor.identity();
        let proof = actor.proof();
        let receipt = Receipt {
            installed: true,
            identity: identity.clone(),
            proof: proof.clone(),
            source: super::super::transport::fixture_source(),
            previous_sources: Vec::new(),
            paired_holder: None,
            launch_account_scope: Err("fixture".into()),
            confirmed_session: None,
            snapshot: Snapshot {
                generation: 77,
                title: Some("final".into()),
                ..Default::default()
            },
            #[cfg(target_os = "macos")]
            detached_cleanup_proved: false,
            compacted: false,
            queue_retained: false,
            queue_digest: None,
            queue_confirmed: false,
            newest: None,
            claude_settings: None,
            antigravity_settings: None,
        };
        save_at(&path, &serde_json::to_vec(&receipt).unwrap()).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let read: Receipt = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(read.identity, identity);
        assert_eq!(read.proof, proof);
        assert_eq!(read.snapshot, receipt.snapshot);
        assert_eq!(
            std::fs::read_dir(directory.path()).unwrap().count(),
            1,
            "atomic publication leaves no startup temporary file"
        );
    }

    #[test]
    fn unconfirmed_final_queue_is_not_recovered_from_snapshot_or_retirement() {
        const EXACT: &str = "chat::runtime::retained_actor::final_snapshot::tests::unconfirmed_final_queue_is_not_recovered_from_snapshot_or_retirement";
        const ROOT: &str = "CAGENTS_UNCONFIRMED_QUEUE_FIXTURE";
        if std::env::var_os(ROOT).is_none() {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", EXACT, "--nocapture"])
                .env_clear()
                .env(ROOT, directory.path())
                .env("HOME", directory.path())
                .env("XDG_RUNTIME_DIR", directory.path())
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "isolated unconfirmed-queue test failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let actor = RemoteActor::fixture();
        let mut identity = actor.identity();
        identity.record.holder = reaped_process();
        identity.record.root = reaped_process();
        let proof = actor.proof();
        let mut source = super::super::transport::fixture_source();
        source.id = identity.record.terminal;
        source.proof = Some(proof.clone());
        source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        source.native_continuity =
            chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL };
        std::fs::create_dir_all(registry::directory(Kind::Native).unwrap()).unwrap();
        let optimistic = chat::QueuedMessage {
            editable: true,
            ..chat::QueuedMessage::new("optimistic".into(), "unconfirmed prompt".into())
        };
        let snapshot = Snapshot {
            exited: true,
            queued_messages: vec![optimistic.clone()],
            session_id: source.launch.session_id.clone(),
            ..Default::default()
        };
        let receipt = RetirementReceipt {
            #[cfg(target_os = "macos")]
            detached_cleanup_proved: true,
            installed: true,
            identity: identity.clone(),
            proof: proof.clone(),
            source: source.clone(),
            previous_sources: Vec::new(),
            launch_account_scope: Err("fixture".into()),
            confirmed_session: source.launch.session_id.clone(),
            paired_holder: None,
        };
        save(
            true,
            &identity,
            &proof,
            &source,
            &[],
            None,
            Err("fixture"),
            source.launch.session_id.as_deref(),
            &snapshot,
            None,
            None,
            false,
            None,
            None,
            #[cfg(target_os = "macos")]
            true,
        )
        .unwrap();
        publish_retirement(receipt, &source).unwrap();

        assert_eq!(
            read_exited_recovery_queue(&identity, &proof, &source).unwrap(),
            None,
            "unconfirmed snapshot queue must not leak through read_exited_recovery_queue"
        );
        let RetirementInspection::Verified(retired) =
            inspect_retirement(&identity.record, &proof).unwrap()
        else {
            panic!("retirement must be verified");
        };
        assert_eq!(
            retired.queue_for(&source),
            None,
            "unconfirmed snapshot queue must not leak through VerifiedRetirement::queue_for"
        );
        assert_eq!(retired.confirmed_queue_for(&source), None);

        // Once the helper attests that the snapshot queue is exact, both readers recover it.
        save(
            true,
            &identity,
            &proof,
            &source,
            &[],
            None,
            Err("fixture"),
            source.launch.session_id.as_deref(),
            &snapshot,
            None,
            None,
            true,
            None,
            None,
            #[cfg(target_os = "macos")]
            true,
        )
        .unwrap();
        assert_eq!(
            read_exited_recovery_queue(&identity, &proof, &source).unwrap(),
            Some(vec![optimistic.clone()])
        );
        let RetirementInspection::Verified(retired) =
            inspect_retirement(&identity.record, &proof).unwrap()
        else {
            panic!("retirement must remain verified");
        };
        assert_eq!(
            retired.queue_for(&source),
            Some(chat::ExitedQueue {
                messages: vec![optimistic],
                confirmed_session: source.launch.session_id.clone(),
                account_scope: None,
            })
        );
    }

    #[test]
    fn dead_helper_discovery_beside_verified_retirement_is_retired_without_mutating_read_only_inspection()
     {
        const EXACT: &str = "chat::runtime::retained_actor::final_snapshot::tests::dead_helper_discovery_beside_verified_retirement_is_retired_without_mutating_read_only_inspection";
        const ROOT: &str = "CAGENTS_DEAD_RETIREMENT_DISCOVERY_FIXTURE";
        if std::env::var_os(ROOT).is_none() {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", EXACT, "--nocapture"])
                .env_clear()
                .env(ROOT, directory.path())
                .env("HOME", directory.path())
                .env("XDG_RUNTIME_DIR", directory.path())
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "isolated dead-discovery retirement test failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let actor = RemoteActor::fixture();
        let mut identity = actor.identity();
        identity.record.holder = reaped_process();
        identity.record.root = reaped_process();
        let proof = actor.proof();
        let mut source = super::super::transport::fixture_source();
        source.id = identity.record.terminal;
        source.proof = Some(proof.clone());
        source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        source.native_continuity =
            chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL };
        let directory = registry::directory(Kind::Native).unwrap();
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        let snapshot = Snapshot {
            exited: true,
            session_id: source.launch.session_id.clone(),
            ..Default::default()
        };
        save(
            true,
            &identity,
            &proof,
            &source,
            &[],
            None,
            Err("fixture"),
            source.launch.session_id.as_deref(),
            &snapshot,
            None,
            None,
            true,
            None,
            None,
            #[cfg(target_os = "macos")]
            true,
        )
        .unwrap();
        publish_retirement(
            RetirementReceipt {
                #[cfg(target_os = "macos")]
                detached_cleanup_proved: true,
                installed: true,
                identity: identity.clone(),
                proof: proof.clone(),
                source: source.clone(),
                previous_sources: Vec::new(),
                launch_account_scope: Err("fixture".into()),
                confirmed_session: source.launch.session_id.clone(),
                paired_holder: None,
            },
            &source,
        )
        .unwrap();

        let socket = registry::socket(&directory, identity.record.terminal);
        let record_path = directory.join(format!("{}.json", identity.record.terminal));
        identity.record.create(&directory).unwrap();

        // A still-listening socket must refuse discovery retirement even when
        // the recorded holder PID is dead.
        let listener = registry::bind(&socket).unwrap();
        assert!(matches!(
            inspect_retirement(&identity.record, &proof).unwrap(),
            RetirementInspection::ExitedUnproved
        ));
        assert!(
            retire_dead_discovery(&identity.record, &proof, Some(&identity), true).is_err(),
            "a listening socket must prevent stale discovery removal"
        );
        assert!(record_path.exists() && socket.exists());

        // Dropping the listener leaves a dead socket file beside `{terminal}.json`.
        drop(listener);
        assert!(socket.exists());
        // Read-only inspection stays non-mutating and reports ExitedUnproved.
        assert!(matches!(
            inspect_retirement(&identity.record, &proof).unwrap(),
            RetirementInspection::ExitedUnproved
        ));
        assert!(record_path.exists());

        // Active recovery retires the stale socket and discovery record,
        // unblocking verified retirement inspection.
        assert!(retire_dead_discovery(&identity.record, &proof, Some(&identity), true).unwrap());
        assert!(!socket.exists());
        assert!(!record_path.exists());
        assert!(matches!(
            inspect_retirement(&identity.record, &proof).unwrap(),
            RetirementInspection::Verified(_)
        ));

        // Concurrent unlink of a dead socket between `symlink_metadata` and
        // `connect` must not abort discovery retirement.
        identity.record.create(&directory).unwrap();
        let dead = registry::bind(&socket).unwrap();
        drop(dead);
        assert!(socket.exists() && record_path.exists());
        retire_stopped_discovery_with_hook(&identity.record, || {
            std::fs::remove_file(&socket).unwrap();
        })
        .unwrap();
        assert!(!socket.exists());
        assert!(!record_path.exists());

        // Concurrent socket replacement by a successor between
        // `symlink_metadata` and `connect` must leave the successor untouched.
        {
            use std::os::unix::fs::MetadataExt;
            identity.record.create(&directory).unwrap();
            let dead = registry::bind(&socket).unwrap();
            drop(dead);
            let dead_meta = std::fs::symlink_metadata(&socket).unwrap();
            let dead_identity = (dead_meta.dev(), dead_meta.ino());
            let mut successor_listener = None;
            let mut successor_identity = None;
            retire_stopped_discovery_with_hook(&identity.record, || {
                let replacement = directory.join("replacement.sock");
                let listener = registry::bind(&replacement).unwrap();
                std::fs::rename(&replacement, &socket).unwrap();
                let meta = std::fs::symlink_metadata(&socket).unwrap();
                successor_identity = Some((meta.dev(), meta.ino()));
                successor_listener = Some(listener);
            })
            .unwrap();
            let meta = std::fs::symlink_metadata(&socket).unwrap();
            assert_ne!(Some(dead_identity), successor_identity);
            assert_eq!(Some((meta.dev(), meta.ino())), successor_identity);
            assert!(record_path.exists());
            drop(successor_listener);
            std::fs::remove_file(&socket).unwrap();
            identity.record.remove_record(&directory).unwrap();
        }

        // Without `.retired`, dead discovery must never be retired as verified.
        identity.record.create(&directory).unwrap();
        std::fs::remove_file(retirement_path(&identity.record).unwrap()).unwrap();
        assert!(!retire_dead_discovery(&identity.record, &proof, Some(&identity), true).unwrap());
        assert!(record_path.exists());
        identity.record.remove_record(&directory).unwrap();
    }

    #[test]
    fn read_exited_recovery_queue_strict_rejects_missing_or_corrupt_payload_and_clear_removes_it() {
        const EXACT: &str = "chat::runtime::retained_actor::final_snapshot::tests::read_exited_recovery_queue_strict_rejects_missing_or_corrupt_payload_and_clear_removes_it";
        const ROOT: &str = "CAGENTS_STRICT_FINAL_QUEUE_FIXTURE";
        if std::env::var_os(ROOT).is_none() {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", EXACT, "--nocapture"])
                .env_clear()
                .env(ROOT, directory.path())
                .env("HOME", directory.path())
                .env("XDG_RUNTIME_DIR", directory.path())
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "isolated strict final-queue test failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let actor = RemoteActor::fixture();
        let mut identity = actor.identity();
        identity.record.holder = reaped_process();
        identity.record.root = reaped_process();
        let proof = actor.proof();
        let mut source = super::super::transport::fixture_source();
        source.id = identity.record.terminal;
        source.proof = Some(proof.clone());
        source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        source.native_continuity =
            chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL };
        std::fs::create_dir_all(registry::directory(Kind::Native).unwrap()).unwrap();

        let messages = vec![chat::QueuedMessage {
            id: "msg-1".into(),
            text: "held prompt".into(),
            editable: true,
            delivery: Default::default(),
            attachments: Vec::new(),
        }];
        let digest = save_recovery_queue(&identity.record, &messages).unwrap();
        save(
            true,
            &identity,
            &proof,
            &source,
            &[],
            None,
            Err("fixture unknown account"),
            source.launch.session_id.as_deref(),
            &Snapshot {
                exited: true,
                ..Default::default()
            },
            None,
            Some(digest),
            false,
            None,
            None,
            #[cfg(target_os = "macos")]
            true,
        )
        .unwrap();

        assert_eq!(
            read_exited_recovery_queue_strict(&identity, &proof, &source).unwrap(),
            Some(messages.clone())
        );

        // Corrupt `.final-queue` (digest mismatch / corrupt postcard) MUST return Err.
        let queue_file = recovery_path(&identity.record).unwrap();
        std::fs::write(&queue_file, b"corrupt-bytes").unwrap();
        assert!(read_exited_recovery_queue_strict(&identity, &proof, &source).is_err());

        // Missing `.final-queue` when receipt names a digest MUST return Err.
        std::fs::remove_file(&queue_file).unwrap();
        assert!(read_exited_recovery_queue_strict(&identity, &proof, &source).is_err());

        // Restore valid payload, then verify clear_recovery_queue clears both `.final` and `.final-queue`.
        let restored = save_recovery_queue(&identity.record, &messages).unwrap();
        assert_eq!(restored, digest);
        assert!(queue_file.is_file());
        clear_recovery_queue(&identity, &proof, &source).unwrap();
        assert!(!queue_file.exists());
        assert_eq!(
            read_exited_recovery_queue_strict(&identity, &proof, &source).unwrap(),
            None
        );
    }
}
