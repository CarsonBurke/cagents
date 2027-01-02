use super::{ClientId, error, retryable_unavailable};
use crate::digest::DigestWriter;
use crate::{
    chat::{ExitedQueue, QueuedMessage, Session, exited_queue_fingerprint},
    fs_safety::{self, Root},
    model::{BootId, TerminalId},
    terminal_ipc::{
        EXITED_QUEUE_PAGE_BYTES, ExitedQueuePage, FrameError, MAX_EXITED_QUEUE_BYTES,
        ProtocolError, read_frame, write_frame,
    },
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read, Seek, Write},
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};
use uuid::Uuid;

/// Bound the bytes retained across connections independently of any provider's
/// per-queue limit. Completed, disconnected and superseded transfers release
/// their buffers. Later reads or starts also reclaim timed-out transfers.
const MAX_PENDING_BYTES: usize = 108 * 1024 * 1024;
const PAGE_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Default)]
pub(in crate::host) struct Transfers {
    active: BTreeMap<ClientId, Transfer>,
}

/// Leaf-locked handle to the host's retired-queue [`Transfers`], shared
/// between `HostLock` and `HostState` so resume preparation and paging do not
/// contend on `HostMutex<HostState>`.
///
/// Lock order: if both `HostMutex<HostState>` and this lock are held (such as
/// during client disconnect or validated queue attachment), `HostMutex<HostState>`
/// is always acquired first.
#[derive(Clone, Default)]
pub(in crate::host) struct SharedTransfers(std::sync::Arc<Mutex<Transfers>>);

impl SharedTransfers {
    pub(in crate::host) fn remove(&self, client: ClientId) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(client);
    }

    pub(super) fn begin(
        &self,
        client: ClientId,
        source: TerminalId,
        bytes: Vec<u8>,
        now: Instant,
    ) -> Result<ExitedQueuePage, ProtocolError> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .begin(client, source, bytes, now)
    }

    pub(super) fn read(
        &self,
        client: ClientId,
        source: TerminalId,
        receipt: Uuid,
        offset: u32,
        now: Instant,
    ) -> Result<ExitedQueuePage, ProtocolError> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .read(client, source, receipt, offset, now)
    }
}

struct Transfer {
    source: TerminalId,
    receipt: Uuid,
    bytes: Vec<u8>,
    next: usize,
    expires: Instant,
}

impl Transfer {
    fn page(&mut self, now: Instant) -> ExitedQueuePage {
        let offset = self.next;
        self.next = (offset + EXITED_QUEUE_PAGE_BYTES).min(self.bytes.len());
        self.expires = now + PAGE_TIMEOUT;
        ExitedQueuePage {
            receipt: self.receipt,
            total: self.bytes.len() as u32,
            offset: offset as u32,
            bytes: self.bytes[offset..self.next].to_vec(),
        }
    }
}

pub(super) fn encode(queue: &ExitedQueue) -> Result<Vec<u8>, ProtocolError> {
    let size = postcard::experimental::serialized_size(queue)
        .map_err(|_| error("Could not encode the retired input queue"))?;
    if size > MAX_EXITED_QUEUE_BYTES {
        return Err(error("The retired input queue exceeds its replay limit"));
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| retryable_unavailable("Could not allocate the retired input queue"))?;
    bytes.resize(size, 0);
    postcard::to_slice(queue, &mut bytes)
        .map_err(|_| error("Could not encode the retired input queue"))?;
    Ok(bytes)
}

impl Transfers {
    pub(in crate::host) fn remove(&mut self, client: ClientId) {
        self.active.remove(&client);
    }

    pub(super) fn begin(
        &mut self,
        client: ClientId,
        source: TerminalId,
        bytes: Vec<u8>,
        now: Instant,
    ) -> Result<ExitedQueuePage, ProtocolError> {
        self.remove(client);
        self.active.retain(|_, transfer| transfer.expires > now);
        let mut transfer = Transfer {
            source,
            receipt: Uuid::new_v4(),
            bytes,
            next: 0,
            expires: now,
        };
        if transfer.bytes.len() > EXITED_QUEUE_PAGE_BYTES
            && self
                .active
                .values()
                .map(|other| other.bytes.len())
                .sum::<usize>()
                + transfer.bytes.len()
                > MAX_PENDING_BYTES
        {
            return Err(retryable_unavailable(
                "Other retired input queues are still transferring. Try again shortly",
            ));
        }
        let page = transfer.page(now);
        if transfer.next < transfer.bytes.len() {
            self.active.insert(client, transfer);
        }
        Ok(page)
    }

    pub(super) fn read(
        &mut self,
        client: ClientId,
        source: TerminalId,
        receipt: Uuid,
        offset: u32,
        now: Instant,
    ) -> Result<ExitedQueuePage, ProtocolError> {
        self.active.retain(|_, transfer| transfer.expires > now);
        let transfer = self.active.get_mut(&client).ok_or_else(|| {
            retryable_unavailable(
                "The retired input queue transfer ended. Resume the conversation again",
            )
        })?;
        if transfer.source != source
            || transfer.receipt != receipt
            || transfer.next != offset as usize
        {
            return Err(error(
                "The retired input queue page does not match its transfer",
            ));
        }
        let page = transfer.page(now);
        if transfer.next == transfer.bytes.len() {
            self.remove(client);
        }
        Ok(page)
    }
}

#[cfg(test)]
mod tests;

/// A completed direct provider can lose its host record before its window
/// acknowledges the queue. Publish a private receipt before removing that record.
#[derive(Default)]
pub(in crate::host) struct Archive {
    storage: Option<Storage>,
    writer: Mutex<()>,
    state: Mutex<ArchiveState>,
}

/// Leaf-locked handle to the host's [`Archive`], shared between `HostLock` and
/// `HostState` so callers reach the archive without acquiring `HostMutex<HostState>`.
#[derive(Clone, Default)]
pub(in crate::host) struct SharedArchive(
    std::sync::Arc<std::sync::RwLock<std::sync::Arc<Archive>>>,
);

impl SharedArchive {
    pub(in crate::host) fn get(&self) -> std::sync::Arc<Archive> {
        self.0.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub(in crate::host) fn replace(&self, archive: std::sync::Arc<Archive>) {
        *self.0.write().unwrap_or_else(|p| p.into_inner()) = archive;
    }
}

/// A move's custody of what the conversation's ended provider left queued.
/// Meanwhile no window is told of it or given it. Dropping this ends that,
/// however the move ends.
#[must_use]
pub(super) struct MoveHold {
    archive: Arc<Archive>,
    execution: Uuid,
}

impl Drop for MoveHold {
    fn drop(&mut self) {
        self.archive
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .held_for_move
            .remove(&self.execution);
    }
}

struct Storage {
    directory: PathBuf,
    boot: BootId,
}

const MAX_ARCHIVED_RECEIPTS: usize = 128;
const STAGING_PREFIX: &str = ".pending-";
const RECEIPT_MAGIC: [u8; 8] = *b"CAGQUEUE";
const RECEIPT_V1: u8 = 1;
const CHECKSUM_BYTES: usize = 32;

#[derive(Default)]
struct ArchiveState {
    directory: Option<Root>,
    entries: Vec<ArchivedTransfer>,
    returned: BTreeSet<Uuid>,
    held_for_move: BTreeSet<Uuid>,
    bytes: usize,
}

// The version covers both this postcard frame and the queue payload. Keep
// the old reader when changing either layout so an upgrade can return it.
#[derive(serde::Serialize, serde::Deserialize)]
struct Receipt {
    original: Session,
    current: Session,
    execution: Uuid,
    queue_identity: [u8; 32],
    size: usize,
}

impl Receipt {
    fn names(&self, source: &Session) -> bool {
        [&self.original, &self.current]
            .into_iter()
            .any(|saved| saved == source || same_chat(saved, source))
    }
}

/// A crashed Codex chat or a Claude chat whose limit-held queue was carried
/// leaves a receipt, and it is described otherwise once it runs again, or under
/// another daemon. Under another account, or once closed and reopened, it has
/// a new ID too. Its conversation stays.
fn same_chat(saved: &Session, source: &Session) -> bool {
    let boot = |session: &Session| session.proof.as_ref().map(|proof| proof.boot_id.clone());
    matches!(
        saved.launch.provider,
        crate::agent::Provider::Codex | crate::agent::Provider::Claude
    ) && source.launch.provider == saved.launch.provider
        && saved.launch.session_id.is_some()
        && saved.launch.session_id == source.launch.session_id
        && saved.terminal.is_none()
        && source.terminal.is_none()
        && boot(saved) == boot(source)
}

struct ArchivedTransfer {
    receipt: Receipt,
    path: PathBuf,
    file: File,
    offset: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReceiptLookup {
    MissingSource,
    MissingExecution,
    Found(Vec<u8>),
}

impl ArchivedTransfer {
    fn disk_bytes(&self) -> usize {
        self.offset as usize + self.receipt.size + CHECKSUM_BYTES
    }

    fn verify(&mut self) -> io::Result<()> {
        self.file.rewind()?;
        let mut checksum = DigestWriter(Sha256::new());
        let length = (self.disk_bytes() - CHECKSUM_BYTES) as u64;
        if io::copy(&mut (&mut self.file).take(length), &mut checksum)? != length {
            return Err(invalid_receipt("truncated completed queue receipt"));
        }
        let mut expected = [0; CHECKSUM_BYTES];
        self.file.read_exact(&mut expected)?;
        if <[u8; CHECKSUM_BYTES]>::from(checksum.0.finalize()) != expected {
            return Err(invalid_receipt("completed queue receipt checksum mismatch"));
        }
        Ok(())
    }
}

fn read_queue(file: &File, offset: u64, size: usize) -> Result<Vec<u8>, ProtocolError> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| retryable_unavailable("Could not allocate the retired input queue"))?;
    bytes.resize(size, 0);
    file.read_exact_at(&mut bytes, offset).map_err(|failure| {
        retryable_unavailable(format!("Could not read retained queued input: {failure}"))
    })?;
    Ok(bytes)
}

fn unavailable(failure: io::Error) -> ProtocolError {
    retryable_unavailable(format!("Could not retain ended provider input: {failure}"))
}

impl Storage {
    fn load(&self, byte_limit: usize) -> io::Result<Vec<ArchivedTransfer>> {
        let mut candidates = Vec::new();
        for entry in fs::read_dir(&self.directory)? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::warn!(%error, "could not enumerate a completed queue receipt");
                    continue;
                }
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let path = entry.path();
            // The runtime lease excludes another publisher. A staging file
            // left behind here never became a receipt.
            if name.starts_with(STAGING_PREFIX) {
                Self::discard(&path);
                continue;
            }
            if let Some(id) = name.strip_suffix(".invalid") {
                if Uuid::parse_str(id).is_ok() {
                    self.reap_quarantine(&path);
                } else {
                    Self::discard(&path);
                }
                continue;
            }
            let Some(id) = name.strip_suffix(".receipt") else {
                continue;
            };
            let execution = Uuid::parse_str(id).ok();
            let modified = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            candidates.push((modified, path, execution));
        }
        candidates.sort_unstable();
        let mut entries = Vec::new();
        let mut bytes = 0;
        // Verify only receipts that fit, starting with the newest. Once full,
        // the fixed prefix is enough to distinguish newer formats we must keep.
        for (_, path, execution) in candidates.into_iter().rev() {
            let file = match Self::open(&path) {
                Ok(Some(file)) => file,
                Ok(None) => continue,
                Err(error) => {
                    Self::handle_unreadable(&path, &error);
                    continue;
                }
            };
            let Some(execution) = execution else {
                Self::discard_invalid(
                    &path,
                    &invalid_receipt("invalid completed queue receipt name"),
                );
                continue;
            };
            if entries.len() == MAX_ARCHIVED_RECEIPTS || bytes == byte_limit {
                Self::evict_on_load(&path, execution);
                continue;
            }
            let mut entry = match Self::read_header(file, &path, execution) {
                Ok(entry) => entry,
                Err(error) => {
                    Self::handle_unreadable(&path, &error);
                    continue;
                }
            };
            if entry
                .receipt
                .current
                .proof
                .as_ref()
                .map(|proof| &proof.boot_id)
                != Some(&self.boot)
            {
                Self::discard(&path);
                continue;
            }
            if bytes + entry.disk_bytes() > byte_limit {
                Self::evict_on_load(&path, execution);
                continue;
            }
            if let Err(error) = entry.verify() {
                Self::handle_unreadable(&path, &error);
                continue;
            }
            bytes += entry.disk_bytes();
            entries.push(entry);
        }
        entries.reverse();
        Ok(entries)
    }

    fn reap_quarantine(&self, path: &Path) {
        match Self::open(path) {
            // An older reader quarantined newer formats as well as corruption.
            // Put intact newer formats back where their reader will find them.
            Ok(None) => {
                let result = crate::fs_safety::Root::open(&self.directory).and_then(|root| {
                    let receipt = path.with_extension("receipt");
                    crate::fs_safety::rename_new_within(
                        &root,
                        path.file_name().expect("quarantine has a file name"),
                        receipt.file_name().expect("receipt has a file name"),
                    )
                    .map_err(io::Error::other)
                });
                if let Err(error) = result {
                    tracing::warn!(%error, path = %path.display(), "kept a quarantined newer queue receipt in place");
                }
            }
            Ok(Some(_)) => {
                Self::discard(path);
            }
            Err(error) => Self::handle_unreadable(path, &error),
        }
    }

    fn open(path: &Path) -> io::Result<Option<File>> {
        let mut file = crate::secure_file::open_existing_private_file_readonly(path)?;
        let mut magic = [0; RECEIPT_MAGIC.len()];
        let mut version = [0];
        file.read_exact(&mut magic)?;
        file.read_exact(&mut version)?;
        if magic == RECEIPT_MAGIC && version[0] > RECEIPT_V1 {
            return Ok(None);
        }
        if magic != RECEIPT_MAGIC || version != [RECEIPT_V1] {
            return Err(invalid_receipt("unknown completed queue receipt version"));
        }
        Ok(Some(file))
    }

    fn read_header(mut file: File, path: &Path, execution: Uuid) -> io::Result<ArchivedTransfer> {
        let receipt: Receipt = read_frame(&mut file)
            .map_err(|error| match error {
                FrameError::Io(error) => error,
                FrameError::InvalidLength { .. } | FrameError::InvalidPayload(_) => {
                    io::Error::new(io::ErrorKind::InvalidData, error)
                }
                FrameError::Allocation { .. } => io::Error::other(error),
            })?
            .ok_or_else(|| invalid_receipt("missing completed queue receipt header"))?;
        let offset = file.stream_position()?;
        if receipt.execution != execution
            || receipt.original.id != receipt.current.id
            || !(1..=MAX_EXITED_QUEUE_BYTES).contains(&receipt.size)
        {
            return Err(invalid_receipt("invalid completed queue receipt"));
        }
        let content_bytes = offset + receipt.size as u64;
        if file.metadata()?.len() != content_bytes + CHECKSUM_BYTES as u64 {
            return Err(invalid_receipt("invalid completed queue receipt length"));
        }
        Ok(ArchivedTransfer {
            receipt,
            path: path.to_owned(),
            file,
            offset,
        })
    }

    fn stage(&self, receipt: &Receipt, bytes: &[u8]) -> io::Result<(tempfile::NamedTempFile, u64)> {
        let mut header = RECEIPT_MAGIC.to_vec();
        header.push(RECEIPT_V1);
        write_frame(&mut header, receipt).map_err(io::Error::other)?;
        let mut checksum = Sha256::new();
        checksum.update(&header);
        checksum.update(bytes);
        let mut staged = self.temporary()?;
        staged.write_all(&header)?;
        staged.write_all(bytes)?;
        staged.write_all(&checksum.finalize())?;
        staged.as_file().sync_all()?;
        Ok((staged, header.len() as u64))
    }

    fn temporary(&self) -> io::Result<tempfile::NamedTempFile> {
        tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .tempfile_in(&self.directory)
    }

    fn republish(directory: &Root, mut file: File, size: usize, name: &OsStr) -> io::Result<File> {
        use rustix::fs::{self as rfs, Mode, OFlags};

        #[cfg(test)]
        BEFORE_RECEIPT_REPUBLICATION.with(|hook| {
            if let Some(run) = hook.take() {
                run();
            }
        });

        let staging_key = format!("{STAGING_PREFIX}{}", Uuid::new_v4());
        let staging_name = OsStr::new(&staging_key);
        let mut staged = File::from(rfs::openat(
            directory,
            staging_name,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        let published = (|| {
            file.rewind()?;
            if io::copy(&mut (&mut file).take(size as u64), &mut staged)? != size as u64 {
                return Err(invalid_receipt("truncated completed queue receipt"));
            }
            staged.set_times(fs::FileTimes::new().set_modified(file.metadata()?.modified()?))?;
            staged.sync_all()?;
            fs_safety::rename_new_within(directory, staging_name, name)
                .map_err(io::Error::other)?;
            Ok(staged)
        })();
        if published.is_err() {
            let _ = fs_safety::unlink_within(directory, staging_name);
        }
        published
    }

    fn discard_invalid(path: &Path, error: &io::Error) {
        tracing::warn!(%error, path = %path.display(), "ignored unreadable completed queue receipt");
        Self::discard(path);
    }

    fn handle_unreadable(path: &Path, error: &io::Error) {
        match error.kind() {
            io::ErrorKind::NotFound => (),
            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => {
                Self::discard_invalid(path, error);
            }
            _ => {
                // Leave potentially recoverable data in place. A fault on
                // one file must not hide all other completed queues.
                tracing::warn!(%error, path = %path.display(), "could not inspect completed queue receipt");
            }
        }
    }

    fn evict_on_load(path: &Path, execution: Uuid) {
        if Self::discard(path) {
            tracing::warn!(%execution, "evicted unreturned completed queue receipt at archive capacity");
        }
    }

    fn discard(path: &Path) -> bool {
        if let Err(error) = unlink(path) {
            tracing::warn!(%error, path = %path.display(), "could not remove completed queue receipt file");
            return false;
        }
        true
    }
}

impl Archive {
    pub(in crate::host) fn new(runtime: &Path, boot: BootId) -> Self {
        Self {
            storage: Some(Storage {
                directory: runtime.join("chat-exited-queues-v1"),
                boot,
            }),
            ..Self::default()
        }
    }

    // The writer serializes restore, publication and acknowledgement. Keep
    // filesystem operations outside the index lock, which HostState also uses.
    fn load(&self) -> io::Result<()> {
        if let Some(storage) = &self.storage
            && !self.is_loaded()
        {
            crate::secure_file::prepare_private_directory(&storage.directory)?;
            let directory = Root::open(&storage.directory)?;
            let entries = storage.load(MAX_PENDING_BYTES)?;
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.bytes = entries.iter().map(ArchivedTransfer::disk_bytes).sum();
            state.entries = entries;
            state.directory = Some(directory);
        }
        Ok(())
    }

    fn is_loaded(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .directory
            .is_some()
    }

    /// Restore checked receipt names before the last open descriptors go away.
    pub(in crate::host) fn preserve_on_exit(&self) -> io::Result<()> {
        let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let has_entries = !self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .is_empty();
        if has_entries && let Some(storage) = &self.storage {
            self.recover_directory(storage, true)?;
        }
        Ok(())
    }

    fn recover_directory(&self, storage: &Storage, verify_names: bool) -> io::Result<()> {
        let current = crate::secure_file::reject_symlink_components(&storage.directory)
            .and_then(|()| crate::secure_file::validate_owned_directory(&storage.directory));
        match current {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                crate::secure_file::prepare_private_directory(&storage.directory)?;
            }
            Err(error) => return Err(error),
        }
        let directory = Root::open(&storage.directory)?;
        let named = directory.metadata()?;
        let previous = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .directory
            .as_ref()
            .expect("archive was loaded")
            .try_clone()?;
        let replaced = !same_inode(&named, &previous.metadata()?);
        if !replaced && !verify_names {
            return Ok(());
        }

        // The old directory can disappear while the daemon still owns readable
        // file descriptors. Keep each descriptor until its copy is published.
        let count = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len();
        let mut failure = None;
        for index in 0..count {
            let (file, path, size, execution) = {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let entry = &state.entries[index];
                if state.returned.contains(&entry.receipt.execution) {
                    continue;
                }
                (
                    entry.file.try_clone()?,
                    entry.path.clone(),
                    entry.disk_bytes(),
                    entry.receipt.execution,
                )
            };
            let name = receipt_name(&path)?;
            let recovered = receipt_is_named(&directory, name, &file).and_then(|named| {
                if named || self.returned(execution) {
                    Ok(file)
                } else {
                    Storage::republish(&directory, file, size, name)
                }
            });
            match recovered {
                Ok(file) => {
                    self.state.lock().unwrap_or_else(|e| e.into_inner()).entries[index].file = file
                }
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        fs_safety::sync_directory(&directory)?;
        if replaced && let Some(parent) = storage.directory.parent() {
            fs_safety::sync_directory(&Root::open(parent)?)?;
        }
        // An entry checked earlier may disappear while a later one is
        // republished. Retain custody unless every outstanding name still
        // identifies the exact receipt on the synced directory.
        let entries = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .entries
                .iter()
                .filter(|entry| !state.returned.contains(&entry.receipt.execution))
                .map(|entry| Ok((entry.path.clone(), entry.file.try_clone()?)))
                .collect::<io::Result<Vec<_>>>()?
        };
        for (path, file) in &entries {
            if !receipt_is_named(&directory, receipt_name(path)?, file)? {
                return Err(io::Error::other(format!(
                    "completed queue receipt changed during recovery: {}",
                    path.display()
                )));
            }
        }
        if !same_inode(&named, &fs::symlink_metadata(&storage.directory)?) {
            return Err(io::Error::other(
                "completed queue archive changed during recovery",
            ));
        }
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .directory = Some(directory);
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn retain(
        &self,
        original: Session,
        current: Session,
        execution: Uuid,
        queue_identity: [u8; 32],
        bytes: &[u8],
    ) -> Result<(), ProtocolError> {
        let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let storage = self.writable()?;
        self.retain_beside(
            storage,
            original,
            current,
            execution,
            queue_identity,
            bytes,
            &[],
        )
    }

    /// Retains what an ended provider still had queued, behind what the same
    /// conversation left earlier and no window has taken since. One receipt
    /// then holds all of it, as a window reads only a few. What a move is still
    /// sending stays in that move's own receipt.
    pub(super) fn retain_after_earlier(
        &self,
        original: Session,
        current: Session,
        execution: Uuid,
        queue: ExitedQueue,
    ) -> Result<(), ProtocolError> {
        self.retain_after_earlier_returning(original, current, execution, queue)
            .map(|_| ())
    }

    /// Retains the newly carried prompts for `execution` behind any earlier
    /// unreturned archived prompts for the same conversation, and returns
    /// those earlier unreturned prompts (`preserved_earlier`) in order.
    pub(super) fn retain_for_move(
        &self,
        original: Session,
        current: Session,
        execution: Uuid,
        queue: ExitedQueue,
    ) -> Result<Vec<QueuedMessage>, ProtocolError> {
        let carried_ids: BTreeSet<String> = queue
            .messages
            .iter()
            .map(|message| message.id.clone())
            .collect();
        let merged = self.retain_after_earlier_returning(original, current, execution, queue)?;
        Ok(merged
            .into_iter()
            .filter(|message| !carried_ids.contains(&message.id))
            .collect())
    }

    fn retain_after_earlier_returning(
        &self,
        original: Session,
        current: Session,
        execution: Uuid,
        mut queue: ExitedQueue,
    ) -> Result<Vec<QueuedMessage>, ProtocolError> {
        let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let storage = self.writable()?;
        let mut merged = Vec::new();
        let mut kept = Vec::new();
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.returned.contains(&execution) {
                return Ok(Vec::new());
            }
            // Oldest first. This execution can have a receipt already, from an
            // attempt that did not start.
            for entry in state.entries.iter().filter(|entry| {
                entry.receipt.execution == execution
                    || !state.held_for_move.contains(&entry.receipt.execution)
                        && (entry.receipt.names(&original) || entry.receipt.names(&current))
            }) {
                merged.push(entry.receipt.execution);
                if !state.returned.contains(&entry.receipt.execution) {
                    let file = entry.file.try_clone().map_err(unavailable)?;
                    kept.push((file, entry.offset, entry.receipt.size));
                }
            }
        }
        let mut messages = Vec::new();
        for (file, offset, size) in &kept {
            let earlier: ExitedQueue = postcard::from_bytes(&read_queue(file, *offset, *size)?)
                .map_err(|_| retryable_unavailable("Could not read earlier queued input"))?;
            messages.extend(earlier.messages);
        }
        messages.append(&mut queue.messages);
        let mut seen = BTreeSet::new();
        messages.retain(|message| seen.insert(message.id.clone()));
        queue.messages = messages;
        let too_many = || {
            error(if kept.is_empty() {
                "They are more than cagents can keep for a draft"
            } else {
                "With those kept from earlier, they are more than cagents can keep for a draft. Show the chat in a window to get the earlier ones back, then try again"
            })
        };
        if queue.messages.len() > QueuedMessage::LIMIT {
            return Err(too_many());
        }
        let bytes = encode(&queue).map_err(|failure| {
            if failure.retryable {
                failure
            } else {
                too_many()
            }
        })?;
        let identity =
            exited_queue_fingerprint(queue.messages.iter().map(|message| message.id.as_str()));
        self.retain_beside(
            storage, original, current, execution, identity, &bytes, &merged,
        )?;
        // Should the daemon end before this, both remain, and a window skips
        // the messages it already took.
        for earlier in merged.into_iter().filter(|earlier| *earlier != execution) {
            let index = {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let mut entries = state.entries.iter();
                entries.position(|entry| entry.receipt.execution == earlier)
            };
            if let Some(index) = index
                && let Err(failure) = self.remove_entry(index)
            {
                tracing::warn!(%failure, "could not remove an earlier queue receipt");
            }
        }
        Ok(queue.messages)
    }

    /// Called with the writer held.
    fn writable(&self) -> Result<&Storage, ProtocolError> {
        let storage = self
            .storage
            .as_ref()
            .ok_or_else(|| unavailable(io::Error::other("no daemon runtime directory")))?;
        self.load().map_err(unavailable)?;
        self.recover_directory(storage, false)
            .map_err(unavailable)?;
        Ok(storage)
    }

    /// Called with the writer held. `bytes` include what the receipts of
    /// `merged` hold, so those don't stand in the way.
    #[allow(clippy::too_many_arguments)]
    fn retain_beside(
        &self,
        storage: &Storage,
        original: Session,
        current: Session,
        execution: Uuid,
        queue_identity: [u8; 32],
        bytes: &[u8],
        merged: &[Uuid],
    ) -> Result<(), ProtocolError> {
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.returned.contains(&execution)
                || state.entries.iter().any(|entry| {
                    entry.receipt.execution == execution
                        && entry.receipt.original == original
                        && entry.receipt.current == current
                        && entry.receipt.queue_identity == queue_identity
                })
            {
                return Ok(());
            }
            // An execution's own receipt gives way below to one naming the
            // chat as it is described now.
            if state.entries.iter().any(|entry| {
                if merged.contains(&entry.receipt.execution) {
                    false
                } else if entry.receipt.execution == execution {
                    entry.receipt.queue_identity != queue_identity
                } else {
                    !state.held_for_move.contains(&entry.receipt.execution)
                        && (entry.receipt.names(&original) || entry.receipt.names(&current))
                }
            }) {
                return Err(retryable_unavailable(
                    "Earlier queued input is still available for this exact conversation",
                ));
            }
        }
        let receipt = Receipt {
            original,
            current,
            execution,
            queue_identity,
            size: bytes.len(),
        };
        // Retry any cleanup left by a successful publication before admitting
        // another receipt. An unlink failure can leave at most one extra entry.
        self.trim(MAX_PENDING_BYTES).map_err(unavailable)?;
        let (staged, offset) = match storage.stage(&receipt, bytes) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.recover_directory(storage, false)
                    .map_err(unavailable)?;
                storage.stage(&receipt, bytes)
            }
            result => result,
        }
        .map_err(unavailable)?;
        self.publish(storage, staged, receipt, offset)
            .map_err(unavailable)
    }

    // Called with the writer held. A resident acknowledgement can still mark
    // the execution returned without waiting for disk I/O under HostState.
    fn publish(
        &self,
        storage: &Storage,
        staged: tempfile::NamedTempFile,
        receipt: Receipt,
        offset: u64,
    ) -> io::Result<()> {
        if self.returned(receipt.execution) {
            return Ok(());
        }
        if offset as usize + receipt.size + CHECKSUM_BYTES > MAX_PENDING_BYTES {
            return Err(invalid_receipt(
                "completed queue receipt exceeds the archive limit",
            ));
        }
        let path = storage
            .directory
            .join(format!("{}.receipt", receipt.execution));
        // Entries leave and join only under the writer lock held here.
        let replaced = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .iter()
            .position(|entry| entry.receipt.execution == receipt.execution);
        // An execution may already name a receipt from a newer daemon, which
        // was not loaded here. Also, capacity cleanup must never run on behalf
        // of an unpublished receipt.
        let file = if replaced.is_some() {
            staged.persist(&path)
        } else {
            staged.persist_noclobber(&path)
        }
        .map_err(|failure| failure.error)?;
        let directory = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .directory
            .as_ref()
            .map(Root::try_clone)
            .transpose()?;
        if let Some(directory) = directory {
            fs_safety::sync_directory(&directory)?;
        }
        let entry = ArchivedTransfer {
            receipt,
            path,
            file,
            offset,
        };
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(index) = replaced {
                let earlier = state.entries.remove(index);
                state.bytes -= earlier.disk_bytes();
            }
            state.bytes += entry.disk_bytes();
            state.entries.push(entry);
        }
        if let Err(error) = self.trim(MAX_PENDING_BYTES) {
            tracing::warn!(%error, "could not trim completed queue receipts after publication");
        }
        Ok(())
    }

    fn trim(&self, byte_limit: usize) -> io::Result<()> {
        loop {
            let index = {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.entries.len() <= MAX_ARCHIVED_RECEIPTS && state.bytes <= byte_limit {
                    return Ok(());
                }
                state
                    .entries
                    .iter()
                    .position(|entry| state.returned.contains(&entry.receipt.execution))
                    .or_else(|| {
                        state.entries.iter().position(|entry| {
                            !state.held_for_move.contains(&entry.receipt.execution)
                        })
                    })
                    .unwrap_or(0)
            };
            let (execution, returned) = self.remove_entry(index)?;
            if !returned {
                tracing::warn!(%execution, "evicted unreturned completed queue receipt at archive capacity");
            }
        }
    }

    fn remove_entry(&self, index: usize) -> io::Result<(Uuid, bool)> {
        let (path, file) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let entry = &state.entries[index];
            (entry.path.clone(), entry.file.try_clone()?)
        };
        if is_named(&path, &file)? {
            unlink(&path)?;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = state.entries.remove(index);
        state.bytes -= entry.disk_bytes();
        let execution = entry.receipt.execution;
        Ok((execution, state.returned.contains(&execution)))
    }

    pub(super) fn returned(&self, execution: Uuid) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .returned
            .contains(&execution)
    }

    pub(super) fn mark_returned(&self, execution: Uuid) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .returned
            .insert(execution);
    }

    pub(in crate::host) fn forget_resident(&self, execution: Uuid) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .returned
            .remove(&execution);
    }

    /// Keeps what `execution` left queued for a move of its conversation, for
    /// as long as the hold lives.
    pub(super) fn hold_for_move(self: Arc<Self>, execution: Uuid) -> MoveHold {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .held_for_move
            .insert(execution);
        MoveHold {
            archive: self,
            execution,
        }
    }

    pub(super) fn is_held_for_move(&self, execution: Uuid) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .held_for_move
            .contains(&execution)
    }

    /// Leaves in `queue`, which the ended actor of `source` left, only what no
    /// receipt of the conversation holds: attaching returns those messages,
    /// and a move under way is sending them. A receipt that can't be read
    /// takes nothing out, as a window skips a message it already has.
    pub(super) fn without_archived(
        &self,
        source: &Session,
        mut queue: ExitedQueue,
    ) -> Option<ExitedQueue> {
        if !self.is_loaded() {
            let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(error) = self.load() {
                tracing::warn!(%error, "could not inspect archived queued input");
            }
        }
        let receipts: Vec<_> = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .entries
                .iter()
                .filter(|entry| {
                    entry.receipt.names(source)
                        && !state.returned.contains(&entry.receipt.execution)
                })
                .map(|entry| (entry.file.try_clone(), entry.offset, entry.receipt.size))
                .collect()
        };
        for (file, offset, size) in receipts {
            let archived = file
                .map_err(unavailable)
                .and_then(|file| read_queue(&file, offset, size))
                .and_then(|bytes| {
                    postcard::from_bytes::<ExitedQueue>(&bytes)
                        .map_err(|_| retryable_unavailable("Could not read earlier queued input"))
                });
            match archived {
                Ok(archived) => queue.messages.retain(|message| {
                    !archived
                        .messages
                        .iter()
                        .any(|archived| archived.id == message.id)
                }),
                Err(error) => {
                    tracing::warn!(error = %error.message, "could not compare archived queued input");
                }
            }
        }
        (!queue.messages.is_empty()).then_some(queue)
    }

    pub(super) fn has_execution_receipt(&self, execution: Uuid) -> bool {
        self.execution_receipt_identity(execution).is_some()
    }

    pub(super) fn execution_receipt_identity(&self, execution: Uuid) -> Option<[u8; 32]> {
        if !self.is_loaded() {
            let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(error) = self.load() {
                tracing::warn!(%error, "could not inspect archived queued input");
                return None;
            }
        }
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.returned.contains(&execution) {
            return None;
        }
        state
            .entries
            .iter()
            .rev()
            .find(|entry| entry.receipt.execution == execution)
            .map(|entry| entry.receipt.queue_identity)
    }

    /// Atomically replaces the durable receipt for `execution` with the
    /// remaining unsent `queue`, syncing both the file and directory before
    /// updating in-memory state.
    pub(super) fn replace_held(
        &self,
        original: Session,
        current: Session,
        execution: Uuid,
        queue: &ExitedQueue,
    ) -> Result<(), ProtocolError> {
        let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let storage = self.writable()?;
        let bytes = encode(queue)?;
        let queue_identity =
            exited_queue_fingerprint(queue.messages.iter().map(|message| message.id.as_str()));
        let receipt = Receipt {
            original,
            current,
            execution,
            queue_identity,
            size: bytes.len(),
        };
        let (staged, offset) = match storage.stage(&receipt, &bytes) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.recover_directory(storage, false)
                    .map_err(unavailable)?;
                storage.stage(&receipt, &bytes)
            }
            result => result,
        }
        .map_err(unavailable)?;
        if offset as usize + receipt.size + CHECKSUM_BYTES > MAX_PENDING_BYTES {
            return Err(unavailable(invalid_receipt(
                "completed queue receipt exceeds the archive limit",
            )));
        }
        let path = storage.directory.join(format!("{execution}.receipt"));
        let file = staged
            .persist(&path)
            .map_err(|failure| unavailable(failure.error))?;
        let directory = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .directory
            .as_ref()
            .expect("archive was loaded")
            .try_clone()
            .map_err(unavailable)?;
        fs_safety::sync_directory(&directory).map_err(unavailable)?;
        let entry = ArchivedTransfer {
            receipt,
            path,
            file,
            offset,
        };
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.returned.remove(&execution);
            if let Some(index) = state
                .entries
                .iter()
                .position(|existing| existing.receipt.execution == execution)
            {
                let earlier = state.entries.remove(index);
                state.bytes -= earlier.disk_bytes();
            }
            state.bytes += entry.disk_bytes();
            state.entries.push(entry);
        }
        if let Err(error) = self.trim(MAX_PENDING_BYTES) {
            tracing::warn!(%error, "could not trim completed queue receipts after replacement");
        }
        Ok(())
    }

    /// Removes the durable receipt for `execution`, syncs the archive
    /// directory, clears `held_for_move`, and marks `execution` returned.
    pub(super) fn clear_held(&self, execution: Uuid) -> Result<(), ProtocolError> {
        let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let storage = self.writable()?;
        let matched = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .entries
                .iter()
                .position(|entry| entry.receipt.execution == execution)
        };
        if let Some(index) = matched {
            self.remove_entry(index).map_err(|failure| {
                retryable_unavailable(format!("Could not release carried queued input: {failure}"))
            })?;
        } else {
            let path = storage.directory.join(format!("{execution}.receipt"));
            unlink(&path).map_err(|failure| {
                retryable_unavailable(format!("Could not release carried queued input: {failure}"))
            })?;
        }
        let directory = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .directory
            .as_ref()
            .expect("archive was loaded")
            .try_clone()
            .map_err(unavailable)?;
        fs_safety::sync_directory(&directory).map_err(unavailable)?;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.held_for_move.remove(&execution);
        state.returned.insert(execution);
        Ok(())
    }

    /// Lets go of the receipt for the queue `queue_identity` that `source`
    /// names, or that `execution` wrote, where the queue returned is known to
    /// be its own: the conversation's description can change in between, as
    /// when its paired terminal is released.
    pub(super) fn commit(
        &self,
        source: &Session,
        execution: Option<Uuid>,
        queue_identity: [u8; 32],
    ) -> Result<(), ProtocolError> {
        let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        self.load().map_err(restore_error)?;
        let matched = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.entries.iter().position(|entry| {
                !state.held_for_move.contains(&entry.receipt.execution)
                    && entry.receipt.queue_identity == queue_identity
                    && (execution == Some(entry.receipt.execution) || entry.receipt.names(source))
            })
        };
        if let Some(index) = matched {
            let (removed, _) = self.remove_entry(index).map_err(|failure| {
                retryable_unavailable(format!(
                    "Could not release retained queued input: {failure}"
                ))
            })?;
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .returned
                .insert(removed);
        }
        Ok(())
    }

    pub(super) fn read(
        &self,
        source: &Session,
        execution: Option<Uuid>,
    ) -> Result<ReceiptLookup, ProtocolError> {
        if !self.is_loaded() {
            let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            self.load().map_err(restore_error)?;
        }
        let (file, offset, size) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            // The latest one holds what an earlier one did.
            let mut named = state
                .entries
                .iter()
                .rev()
                .filter(|entry| entry.receipt.names(source))
                .peekable();
            if named.peek().is_none() {
                return Ok(ReceiptLookup::MissingSource);
            }
            let Some(entry) = named.find(|entry| {
                execution.is_none_or(|execution| execution == entry.receipt.execution)
                    && !state.returned.contains(&entry.receipt.execution)
                    && !state.held_for_move.contains(&entry.receipt.execution)
            }) else {
                return Ok(ReceiptLookup::MissingExecution);
            };
            let file = entry.file.try_clone().map_err(|failure| {
                retryable_unavailable(format!("Could not open retained queued input: {failure}"))
            })?;
            (file, entry.offset, entry.receipt.size)
        };
        read_queue(&file, offset, size).map(ReceiptLookup::Found)
    }

    pub(super) fn prior_execution(
        &self,
        requested: &Session,
        attached: &Session,
        resident: Uuid,
    ) -> Option<Uuid> {
        if !self.is_loaded() {
            let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(error) = self.load() {
                tracing::warn!(%error, "could not look for an earlier provider's queued input");
            }
        }
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .entries
            .iter()
            .rev()
            .map(|entry| &entry.receipt)
            .find(|receipt| {
                receipt.execution != resident
                    && !state.returned.contains(&receipt.execution)
                    && !state.held_for_move.contains(&receipt.execution)
                    && receipt.names(requested)
                    && receipt.names(attached)
            })
            .map(|receipt| receipt.execution)
    }

    #[cfg(test)]
    pub(in crate::host) fn read_for_test(
        &self,
        source: &Session,
        execution: Option<Uuid>,
    ) -> Result<Option<ExitedQueue>, ProtocolError> {
        match self.read(source, execution)? {
            ReceiptLookup::Found(bytes) => {
                let queue = postcard::from_bytes(&bytes)
                    .map_err(|_| error("Could not decode archived exited queue"))?;
                Ok(Some(queue))
            }
            ReceiptLookup::MissingSource | ReceiptLookup::MissingExecution => Ok(None),
        }
    }

    #[cfg(test)]
    pub(in crate::host) fn prior_execution_for_test(
        &self,
        requested: &Session,
        attached: &Session,
        resident: Uuid,
    ) -> Option<Uuid> {
        self.prior_execution(requested, attached, resident)
    }

    #[cfg(test)]
    pub(in crate::host) fn retain_for_test(
        &self,
        original: Session,
        current: Session,
        execution: Uuid,
        queue: ExitedQueue,
    ) -> Result<(), ProtocolError> {
        self.retain_after_earlier(original, current, execution, queue)
    }
}

fn same_inode(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    left.dev() == right.dev() && left.ino() == right.ino()
}

fn receipt_name(path: &Path) -> io::Result<&OsStr> {
    path.file_name()
        .ok_or_else(|| invalid_receipt("completed queue receipt has no file name"))
}

fn receipt_is_named(directory: &Root, name: &OsStr, file: &File) -> io::Result<bool> {
    match fs_safety::metadata_beneath(directory, Path::new(name)) {
        Ok(named) if same_inode(&named, &file.metadata()?) => {
            crate::secure_file::validate_private_open_file(&directory.path().join(name), file)?;
            Ok(true)
        }
        Ok(_) => Ok(false),
        Err(error) if error.is_not_found() => Ok(false),
        Err(error) => Err(io::Error::other(error)),
    }
}

#[cfg(test)]
thread_local! {
    static BEFORE_RECEIPT_REPUBLICATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

fn is_named(path: &Path, file: &File) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(named) => Ok(same_inode(&named, &file.metadata()?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn unlink(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn invalid_receipt(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn restore_error(failure: io::Error) -> ProtocolError {
    retryable_unavailable(format!(
        "Could not restore retained queued input: {failure}"
    ))
}
