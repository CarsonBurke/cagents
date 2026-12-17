//! Private, disk-backed transcript. Stable provider IDs and byte-addressed chunks
//! keep both long conversations and a single enormous message pageable, and
//! let one enormous tool result be shown as an excerpt and copied whole.
mod file_changes;
#[cfg(test)]
pub(crate) mod history_test;
mod text_copy;
mod unread;
use super::observed_at;
use crate::chat::{
    Command, CommandAction, Event, Item, ItemContent, Phase, Role, ToolSettlementDetail, ToolStatus,
};
use base64::Engine as _;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
pub use unread::Unread;

/// Outcome of applying a transcript pagination command against the cached store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageResult {
    /// The cached store advanced or repositioned the displayed window directly.
    Cached,
    /// Cached history is exhausted and the live provider adapter may have more.
    AskProvider,
    /// The window is already at the requested edge; nothing changed and the
    /// provider adapter must not be asked.
    AlreadyAtEdge,
}

/// Keep storage failures distinct from malformed provider events until the
/// startup boundary chooses recovery. Ordinary runtime callers still receive
/// the same diagnostic string through their compatibility methods.
#[derive(Debug)]
pub(super) enum StoreError {
    Invalid(String),
    Unavailable(String),
    Contended(String),
}
impl std::fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Unavailable(message) | Self::Contended(message) => {
                message.fmt(formatter)
            }
        }
    }
}
impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode;
        match error.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => {
                Self::Contended(error.to_string())
            }
            Some(
                ErrorCode::PermissionDenied
                | ErrorCode::OutOfMemory
                | ErrorCode::ReadOnly
                | ErrorCode::OperationInterrupted
                | ErrorCode::SystemIoFailure
                | ErrorCode::DiskFull
                | ErrorCode::CannotOpen
                | ErrorCode::FileLockingProtocolFailed,
            ) => Self::Unavailable(error.to_string()),
            _ => Self::Invalid(error.to_string()),
        }
    }
}
impl From<std::io::Error> for StoreError {
    fn from(error: std::io::Error) -> Self {
        Self::Unavailable(error.to_string())
    }
}
impl From<postcard::Error> for StoreError {
    fn from(error: postcard::Error) -> Self {
        Self::Invalid(error.to_string())
    }
}
impl From<String> for StoreError {
    fn from(message: String) -> Self {
        Self::Invalid(message)
    }
}
impl From<&str> for StoreError {
    fn from(message: &str) -> Self {
        Self::Invalid(message.into())
    }
}
impl From<StoreError> for String {
    fn from(error: StoreError) -> Self {
        error.to_string()
    }
}
impl From<StoreError> for crate::chat::protocol::SetupError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Invalid(message) => Self::Invalid(message),
            StoreError::Unavailable(message) | StoreError::Contended(message) => {
                Self::Unavailable(message)
            }
        }
    }
}

const APPEND_BATCH_BYTES: usize = 64 * 1024;

const PART_BYTES: usize = crate::chat::TRANSCRIPT_PART_BYTES;
const WINDOW_BYTES: usize = crate::chat::TRANSCRIPT_WINDOW_BYTES;
pub(super) const WINDOW_ITEMS: usize = 128;
/// What a window charges for an item, at most: every byte of its text, and
/// the metadata, overhead and attachment of each of its rows, a part being
/// one for each `PART_BYTES` (`?1`) of its text. An excerpt or an attachment
/// a window leaves out costs less. Listed with the rows it takes.
const CHARGE: &str = "len0 + len1 + MAX(1, (len0 + ?1 - 1) / ?1) * (length(metadata) + 128 + len2),
     MAX(1, (len0 + ?1 - 1) / ?1)";
// Leave room between provider items for overlapping history pages to supply
// missing records without renumbering the whole conversation on every page.
const ORDINAL_STRIDE: i64 = 1 << 32;
const ORDINAL_LIMIT: i64 = i64::MAX / 2;
/// Matches `journal_size_limit`: the WAL bytes retained between writes.
const WAL_LIMIT: u64 = 1024 * 1024;
/// The heap page cache. The file lives in the runtime directory, normally
/// memory, so every cached page is a second copy of one. Writes fill the
/// cache to this size and it stays full until the turn finishes; long text is
/// read straight from overflow pages and barely uses it. The bundled SQLite
/// manages memory, so every connection in the process shares one cache whose
/// limit is the sum of the open connections' sizes.
const PAGE_CACHE_BYTES: i64 = 1024 * 1024;
/// The serialized item carries identity only, so it is not pageable and must stay small.
const METADATA_LIMIT: usize = 64 * 1024;
/// An identity string a provider can make arbitrarily long is trimmed to this
/// many bytes, so one runaway label costs a label rather than a turn.
const NAME_BYTES: usize = 1024;
/// Paths and snippet text live inside vectors that no chunk can page, so an
/// oversized item keeps at most this much of them. Half the identity budget
/// leaves room for the titles and URLs alongside.
const BULK_BYTES: usize = METADATA_LIMIT / 2;
/// How far before a part's nominal end a patch is searched for the end of a
/// line to be cut at instead.
const LINE_BYTES: usize = 4 * 1024;
/// A command's output, or a tool's input or output, longer than this is shown
/// as an excerpt rather than in parts: paged like prose, one enormous output
/// filled the whole window with parts of itself, leaving no room for the
/// conversation around it.
const EXCERPT_BYTES: usize = 64 * 1024;
/// How much of an excerpted field's start is shown. What was printed first
/// says what ran.
const EXCERPT_HEAD_BYTES: usize = 16 * 1024;
/// How much of an excerpted field's end is shown, the larger share: a
/// command's result and its errors are printed last. Head and tail together
/// stay well under `EXCERPT_BYTES`, so an excerpt always leaves out more than
/// the line saying so adds.
const EXCERPT_TAIL_BYTES: usize = 40 * 1024;
/// Charged for the line an excerpt adds to say how much it left out.
const EXCERPT_GAP_BYTES: usize = 64;
/// Charged per vector element beside its own text to cover what postcard adds:
/// a variant tag and a length prefix per string. Without it an item of many
/// tiny paths could satisfy the text budget and still overrun the serialized one.
const ELEMENT_BYTES: usize = 16;
type Cursor = (i64, usize);

#[derive(Clone, Copy, PartialEq, Eq)]
enum ItemOrigin {
    Live,
    History,
    RecoveredTail { settles_tools: bool },
    RecognizedReceipt,
}

/// A page request that slides the window: it keeps the half the reader is in
/// and fills the other half from further along, so what is on screen stays
/// loaded. `from` is the old edge in the requested direction; a window that
/// does not pass it has made no progress and falls back to a page that starts
/// at that edge.
#[derive(Clone, Copy)]
enum Slide {
    Earlier { from: Cursor },
    Later { from: Cursor },
}
/// Whether the window follows the newest history or stays with a reader
/// who moved away from it.
///
/// A window read back from the conversation's end shows its newest items, so
/// each item that arrives pushes its oldest out. That is right for a reader
/// following along at the end, but one who has scrolled up into it would
/// see what they were reading drop out from under them, into the space
/// standing for unloaded history, while they hold still. A seek says the
/// reader is elsewhere ([`Store::seek`]); going to the end
/// ([`Store::latest`]) says they follow again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reading {
    /// The reader follows the newest history.
    Newest,
    /// The reader moved away from the newest history. A window that reaches
    /// it still starts no later than `from`, the first part of the last such
    /// window, while it has room; the history that arrives after that is
    /// later history, as after any page. Unknown until a window reaches it.
    Held { from: Option<Cursor> },
}
#[derive(Clone, Copy)]
enum LatestBoundary {
    BeforeAll,
    After(i64),
}
/// Keep the rank of the last published boundary. Streaming changes a few
/// rows at a time, so moving the boundary only counts the rows it crosses.
#[derive(Default)]
struct HistoryRank(Option<(i64, u64)>);

#[derive(Clone, Copy)]
enum AppendKind {
    Text { role: Role, thinking: bool },
    ToolInput { offset: usize },
}

struct PendingAppend {
    id: String,
    kind: AppendKind,
    body: String,
    at: Option<u64>,
}

impl PendingAppend {
    fn continues_with(&self, next: &Self) -> bool {
        self.id == next.id
            && self.body.len() + next.body.len() <= APPEND_BATCH_BYTES
            && match (self.kind, next.kind) {
                (
                    AppendKind::Text { role, thinking },
                    AppendKind::Text {
                        role: next_role,
                        thinking: next_thinking,
                    },
                ) => role == next_role && thinking == next_thinking,
                (AppendKind::ToolInput { offset }, AppendKind::ToolInput { offset: next }) => {
                    offset + self.body.len() == next
                }
                _ => false,
            }
    }
}

struct ItemWrite {
    id: String,
    ordinal: i64,
    inserted: bool,
    copy_invalidated: bool,
    index_error: Option<StoreError>,
}

impl HistoryRank {
    fn before(&mut self, db: &Connection, ordinal: i64) -> rusqlite::Result<u64> {
        let (previous, count) = self.0.unwrap_or((i64::MIN, 0));
        if previous == ordinal {
            return Ok(count);
        }
        let delta: u64 = db
            .prepare_cached("SELECT COUNT(*) FROM items WHERE ordinal>=?1 AND ordinal<?2")?
            .query_row([previous.min(ordinal), previous.max(ordinal)], |row| {
                row.get(0)
            })?;
        let count = if previous < ordinal {
            count + delta
        } else {
            count - delta
        };
        self.0 = Some((ordinal, count));
        Ok(count)
    }

    fn inserted(&mut self, ordinal: i64) {
        if let Some((boundary, count)) = &mut self.0
            && ordinal < *boundary
        {
            *count += 1;
        }
    }
}

pub(super) struct Window {
    pub items: Vec<std::sync::Arc<Item>>,
    pub changes: Vec<crate::chat::presentation::ItemChange>,
    pub has_earlier: bool,
    pub has_later: bool,
    pub history: crate::chat::HistoryExtent,
}

/// Where the earlier page that [`Store::fill`] asks for, which no reader
/// asked for, stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fill {
    /// None is outstanding.
    Idle,
    /// It is on its way, and no reader waits for it.
    Requested,
    /// The provider ended its request without the page. Its error, which a
    /// provider answering later reports after that, may still follow.
    Ended,
    /// The provider failed a history request. Nothing asks again until a
    /// page arrives, as with a page the reader asks for.
    Unanswered,
}

struct CacheDirectory {
    path: PathBuf,
    _lease: crate::instance::OwnedLock,
}

impl CacheDirectory {
    fn create(root: &std::path::Path) -> Result<Self, String> {
        let (path, lease) = crate::transcript_cache::create(root)
            .map_err(|error| format!("Cannot create private chat cache: {error}"))?;
        Ok(Self {
            path,
            _lease: lease,
        })
    }
}

impl Drop for CacheDirectory {
    fn drop(&mut self) {
        // A retained journal stays until its owner proves it was drained.
        let _ = crate::transcript_cache::remove_if_reclaimable(&self.path);
    }
}

pub struct Store {
    // Close SQLite before removing its directory and releasing the lease.
    db: Connection,
    reader: CacheReader,
    pub(super) diagnostics: super::child_diagnostics::Backing,
    copy_cache: uuid::Uuid,
    copy_revision: u64,
    copy_projection: Vec<Option<crate::chat::TextCopySource>>,
    presented_cursors: Vec<Cursor>,
    file_revision: u64,
    child_file_ordinal: i64,
    child_files_seen: bool,
    file_index_incomplete: bool,
    file_history_incomplete: bool,
    file_keys: usize,
    applied_files: usize,
    pub(super) file_cwd: Option<PathBuf>,
    pub(super) presented_file_changes: Option<(u64, crate::chat::FileChangesCoverage)>,
    directory: CacheDirectory,
    retained_directory: Option<CacheDirectory>,
    end: Option<Cursor>,
    first: Option<Cursor>,
    newest: Option<Cursor>,
    /// The window last built reached the conversation's end, and the reader
    /// has not asked for the newest one since: `first` is where the window
    /// they are shown, which holds that end, starts.
    reaches_end: bool,
    /// The part in the middle of the window, where a page slide pivots.
    middle: Option<Cursor>,
    forward: Option<Cursor>,
    slide: Option<Slide>,
    paging: bool,
    reading: Reading,
    cached_earlier: bool,
    provider_earlier: bool,
    /// How many items the provider said it holds before its latest page,
    /// when it can tell.
    provider_unfetched: Option<u64>,
    /// Where the oldest item of that page is. The cache can hold older items,
    /// from earlier runs of the provider, that it counts among those.
    provider_floor: Option<i64>,
    item_count: u64,
    window_rank: HistoryRank,
    provider_rank: HistoryRank,
    pending_earlier: Option<Cursor>,
    /// Where the window will end once the provider's earlier page arrives.
    pending_pivot: Option<Cursor>,
    /// The last window read back from its end ran out of cached history
    /// before its item or byte budget, so it holds all of it and has room for
    /// more: an earlier page grows it instead of sliding it. A full window
    /// holding all of it still slides, so that the page shows.
    room: bool,
    /// The earlier page [`Store::fill`] asked for, if any.
    fill: Fill,
    latest_boundary: Option<LatestBoundary>,
    /// The end of the opening history page, even if that row is retracted.
    opening_history_end: Option<(String, i64)>,
    pub dirty: bool,
    /// Dirty identities are bounded even while the conversation is hidden.
    changed: Option<std::collections::HashSet<String>>,
    /// What changed since the conversation's follower last read it.
    following: unread::Following,
    pub presented_generation: Option<u64>,
    pub presentation: Option<crate::chat::presentation::Presentation>,
    pub presented_children: std::collections::HashMap<String, Vec<std::sync::Arc<Item>>>,
    pending_append: Option<PendingAppend>,
    /// A reader can flush a delta. The next successful apply publishes its warning.
    pending_append_warning: Option<String>,
    naming_session: Option<String>,
    opening_title: Option<crate::chat::OpeningTitle>,
    opening_history_complete: bool,
    history_opening: Option<crate::chat::OpeningTitle>,
    /// Items whose receipts were busy during preflight. The actor takes
    /// these when it starts.
    pub(super) startup_receipt_retries: HashSet<String>,
    #[cfg(test)]
    after_history_item_commit: Option<Box<dyn FnOnce() + Send>>,
}

/// A reader of the live cache. Each request sees one committed WAL snapshot,
/// including its cursor authority and the chunks it names.
#[derive(Clone)]
pub(super) struct CacheReader {
    path: PathBuf,
    epoch: Arc<AtomicU64>,
    #[cfg(test)]
    pub(super) receipt_reads: Arc<std::sync::atomic::AtomicUsize>,
}
impl CacheReader {
    pub(super) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    pub(super) fn file_query(
        &self,
        command: &Command,
    ) -> Result<Option<crate::chat::FileChangeReply>, String> {
        self.read(|db| {
            file_changes::FileIndex(db)
                .query(command)
                .map_err(StoreError::from)
        })
        .map_err(String::from)
    }

    pub(super) fn text_copy(
        &self,
        source: &crate::chat::TextCopySource,
        offset: u64,
    ) -> Result<crate::chat::TextCopyPage, String> {
        self.read(|db| {
            let cache = db.query_row("SELECT id FROM copy_cache", [], |row| {
                row.get::<_, Vec<u8>>(0)
            })?;
            let cache = uuid::Uuid::from_slice(&cache).map_err(|error| error.to_string())?;
            text_copy::text_copy(db, cache, source, offset).map_err(StoreError::from)
        })
        .map_err(String::from)
    }

    pub(super) fn receipt_candidates(
        &self,
        pending: &HashSet<String>,
        checked: &mut Vec<String>,
    ) -> Result<Vec<Item>, StoreError> {
        #[cfg(test)]
        self.receipt_reads.fetch_add(1, Ordering::Relaxed);
        self.read(|db| {
            let mut query = db.prepare_cached("SELECT metadata,len0 FROM items WHERE id=?1")?;
            let mut items = Vec::new();
            let mut bytes = 0;
            for id in pending.iter().take(WINDOW_ITEMS) {
                let mut read = || -> Result<_, StoreError> {
                    let row: Option<(Vec<u8>, usize)> = query
                        .query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))
                        .optional()?;
                    let Some((metadata, length)) = row else {
                        return Ok(true);
                    };
                    let mut item: Item = postcard::from_bytes(&metadata)?;
                    if item.role == Role::User
                        && let ItemContent::Text {
                            text,
                            thinking: false,
                            ..
                        } = &mut item.content
                    {
                        if length > super::FRAME_LIMIT {
                            return Err("Courier prompt exceeds the provider frame limit".into());
                        }
                        // A prompt can span multiple displayed rows. Read it
                        // whole, while bounding the size of a retry batch.
                        if bytes != 0 && length > WINDOW_BYTES.saturating_sub(bytes) {
                            return Ok(false);
                        }
                        let data = read_field(db, id, 0, 0, length)?;
                        if data.len() != length {
                            return Err("Courier prompt has incomplete cached text".into());
                        }
                        *text = String::from_utf8(data).map_err(|error| error.to_string())?;
                        bytes += length;
                        items.push(item);
                    }
                    Ok(true)
                };
                match read() {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error @ (StoreError::Contended(_) | StoreError::Unavailable(_))) => {
                        return Err(error);
                    }
                    Err(error) => {
                        tracing::warn!(%error, item_id = %brief(id), "skipping unreadable courier prompt in transcript cache");
                    }
                }
                checked.push(id.clone());
            }
            Ok(items)
        })
    }

    fn read<T>(
        &self,
        read: impl FnOnce(&Connection) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut db =
            Connection::open_with_flags(&self.path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        // WAL readers normally proceed while persistence writes. Keep
        // SQLite's own wait bounded if it needs to recover the WAL.
        db.busy_timeout(std::time::Duration::from_millis(100))?;
        let snapshot = db.transaction()?;
        read(&snapshot)
    }
}

fn read_field(
    db: &Connection,
    id: &str,
    field: i64,
    start: usize,
    end: usize,
) -> Result<Vec<u8>, StoreError> {
    if end <= start {
        return Ok(Vec::new());
    }
    let mut statement = db.prepare_cached("SELECT substr(data,MAX(?3-position,0)+1,MIN(position+length(data),?4)-MAX(position,?3)) FROM chunks WHERE id=?1 AND field=?2 AND position>=COALESCE((SELECT MAX(position) FROM chunks WHERE id=?1 AND field=?2 AND position<=?3),?3) AND position<?4 AND position+length(data)>?3 ORDER BY position")?;
    let rows = statement.query_map(params![id, field, start as i64, end as i64], |row| {
        row.get::<_, Vec<u8>>(0)
    })?;
    let mut result = Vec::with_capacity(end - start);
    for row in rows {
        result.extend(row?);
    }
    Ok(result)
}

fn prefer_opening(
    earlier: Option<crate::chat::OpeningTitle>,
    later: Option<crate::chat::OpeningTitle>,
) -> Option<crate::chat::OpeningTitle> {
    if earlier.as_ref().is_some_and(|title| title.provisional())
        && later.as_ref().is_some_and(|title| !title.provisional())
    {
        later
    } else {
        earlier.or(later)
    }
}

impl Store {
    pub(super) fn invalidate_presentations(&self) {
        self.reader.epoch.fetch_add(1, Ordering::AcqRel);
    }

    pub(super) fn reader(&self) -> CacheReader {
        self.reader.clone()
    }

    #[cfg(test)]
    pub(super) fn directory(&self) -> &std::path::Path {
        &self.directory.path
    }

    pub(super) fn retained_directory(&mut self) -> Result<&std::path::Path, String> {
        self.retained_directory_at(&Self::runtime_root()?)
    }

    fn retained_directory_at(
        &mut self,
        root: &std::path::Path,
    ) -> Result<&std::path::Path, String> {
        if self.retained_directory.is_none() {
            self.retained_directory = Some(CacheDirectory::create(root)?);
        }
        Ok(&self.retained_directory.as_ref().unwrap().path)
    }
    pub(super) fn diagnostic_source(
        &self,
        id: &str,
    ) -> Result<Option<crate::chat::TextCopySource>, String> {
        self.copy_parent_source(id).map_err(String::from)
    }
    pub(super) fn diagnostic_boundary(&self, id: &str, offset: usize) -> Result<bool, String> {
        let byte = self.field(id, 0, offset, offset + 1)?;
        let Some(byte) = byte.first() else {
            return Err("Original diagnostic range is unavailable".into());
        };
        Ok(byte & 0xc0 != 0x80)
    }
    #[cfg(test)]
    pub(super) fn read_only_for_test(&mut self) -> Result<(), String> {
        self.db
            .pragma_update(None, "query_only", true)
            .map_err(|error| error.to_string())
    }
    #[cfg(test)]
    pub(super) fn defer_text_warning_for_test(&mut self, warning: &str) {
        self.pending_append_warning = Some(warning.into());
    }
    /// Decode once at ingestion. Snapshots carry a small path, never megabytes
    /// of base64, and identical payloads share the same private file.
    fn image_file(&self, url: &str) -> Result<String, String> {
        if url.len() > crate::chat::MAX_INLINE_IMAGE_URL_BYTES {
            return Err("Image exceeds the 16 MiB image limit".into());
        }
        let (header, encoded) = url.split_once(";base64,").ok_or("Invalid inline image")?;
        let extension = match header {
            "data:image/png" => "png",
            "data:image/jpeg" => "jpg",
            "data:image/webp" => "webp",
            "data:image/gif" => "gif",
            _ => return Err("Unsupported inline image format".into()),
        };
        let digest = Sha256::digest(url.as_bytes());
        let path = self
            .directory
            .path
            .join(format!("image-{digest:x}.{extension}"));
        if !path.exists() {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map_err(|_| "Invalid inline image encoding")?;
            if bytes.len() > crate::chat::MAX_INLINE_IMAGE_BYTES {
                return Err("Image exceeds the 16 MiB image limit".into());
            }
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .map_err(|e| e.to_string())?;
            if let Err(error) = file.write_all(&bytes) {
                let _ = fs::remove_file(&path);
                return Err(error.to_string());
            }
        }
        Ok(path.to_string_lossy().into_owned())
    }
    /// Check every resident parent item and body chunk against a fresh provider
    /// reload. Keep memory bounded to one metadata record or 128 KiB chunk;
    /// paging windows alone cannot establish transcript preservation.
    pub(super) fn is_covered_by(&mut self, reloaded: &Self) -> Result<bool, String> {
        self.flush_append()?;
        // Child sidecars are independent sources. Parent rows alone cannot
        // establish that their transcript and edit index can be recovered.
        if self.child_files_seen
            || self.file_index_incomplete
            || !self.presented_children.is_empty()
            || !self.diagnostics.is_empty()
        {
            return Ok(false);
        }
        let mut items = self
            .db
            .prepare("SELECT id,metadata,len0,len1,len2,spans FROM items ORDER BY ordinal")
            .map_err(|error| error.to_string())?;
        let mut rows = items.query([]).map_err(|error| error.to_string())?;
        let mut last_ordinal = None;
        while let Some(row) = rows.next().map_err(|error| error.to_string())? {
            let id: String = row.get(0).map_err(|error| error.to_string())?;
            let resident: (Vec<u8>, i64, i64, i64, Vec<u8>) = (
                row.get(1).map_err(|error| error.to_string())?,
                row.get(2).map_err(|error| error.to_string())?,
                row.get(3).map_err(|error| error.to_string())?,
                row.get(4).map_err(|error| error.to_string())?,
                row.get(5).map_err(|error| error.to_string())?,
            );
            let loaded: Option<(i64, (Vec<u8>, i64, i64, i64, Vec<u8>))> = reloaded
                .db
                .query_row(
                    "SELECT ordinal,metadata,len0,len1,len2,spans FROM items WHERE id=?1",
                    [&id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            (
                                row.get(1)?,
                                row.get(2)?,
                                row.get(3)?,
                                row.get(4)?,
                                row.get(5)?,
                            ),
                        ))
                    },
                )
                .optional()
                .map_err(|error| error.to_string())?;
            let Some((ordinal, contents)) = loaded else {
                return Ok(false);
            };
            if contents != resident || last_ordinal.is_some_and(|previous| ordinal <= previous) {
                return Ok(false);
            }
            last_ordinal = Some(ordinal);
        }
        let mut chunks = self
            .db
            .prepare("SELECT id,field,position,data FROM chunks")
            .map_err(|error| error.to_string())?;
        let mut rows = chunks.query([]).map_err(|error| error.to_string())?;
        while let Some(row) = rows.next().map_err(|error| error.to_string())? {
            let id: String = row.get(0).map_err(|error| error.to_string())?;
            let field: i64 = row.get(1).map_err(|error| error.to_string())?;
            let position: i64 = row.get(2).map_err(|error| error.to_string())?;
            let resident: Vec<u8> = row.get(3).map_err(|error| error.to_string())?;
            let loaded: Option<Vec<u8>> = reloaded
                .db
                .query_row(
                    "SELECT data FROM chunks WHERE id=?1 AND field=?2 AND position=?3",
                    params![id, field, position],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| error.to_string())?;
            if loaded.as_ref() != Some(&resident) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn new() -> Result<Self, String> {
        Self::with_budget(false)
    }
    pub(super) fn diagnostic_backing() -> Result<Self, String> {
        Self::with_budget(true)
    }
    fn runtime_root() -> Result<PathBuf, String> {
        // Tests, including the daemon crate's, keep their stores out of the
        // person's runtime directory.
        if crate::test_binary::is_test_binary() {
            Ok(std::env::temp_dir())
        } else {
            crate::daemon::RuntimePaths::discover()
                .map(|paths| paths.directory)
                .map_err(|e| e.to_string())
        }
    }
    fn with_budget(diagnostic: bool) -> Result<Self, String> {
        if !diagnostic && !crate::test_binary::is_test_binary() {
            match Self::on_disk() {
                Ok(store) => return Ok(store),
                Err(error) => {
                    tracing::warn!(%error, "using the runtime directory for the live transcript cache")
                }
            }
        }
        Self::at_with_budget(Self::runtime_root()?, diagnostic)
    }

    fn on_disk() -> Result<Self, String> {
        let root =
            crate::transcript_cache::disk_root().ok_or("No per-user transcript cache directory")?;
        let root = crate::transcript_cache::prepare_disk_root(&root)
            .map_err(|error| format!("Cannot prepare private transcript cache: {error}"))?;
        Self::at_with_budget(root, false)
    }
    #[cfg(test)]
    fn at(root: PathBuf) -> Result<Self, String> {
        Self::at_with_budget(root, false)
    }
    fn at_with_budget(root: PathBuf, diagnostic: bool) -> Result<Self, String> {
        let directory = CacheDirectory::create(&root)?;
        let path = directory.path.join("transcript.sqlite");
        {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .map_err(|e| e.to_string())?;
            let db = Connection::open_with_flags(
                &path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|e| e.to_string())?;
            if diagnostic {
                // One private backing per actor, not one connection per child.
                // Limit the database before schema or payload writes. DELETE
                // journal mode avoids an independently growing WAL/SHM pair.
                db.execute_batch("PRAGMA page_size=4096; PRAGMA max_page_count=3072; PRAGMA journal_mode=DELETE; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-256; PRAGMA mmap_size=0; PRAGMA journal_size_limit=0; PRAGMA temp_store=MEMORY; PRAGMA foreign_keys=ON;")
                    .map_err(|error| error.to_string())?;
                let mode: String = db
                    .pragma_query_value(None, "journal_mode", |row| row.get(0))
                    .map_err(|error| error.to_string())?;
                let page: u64 = db
                    .pragma_query_value(None, "page_size", |row| row.get(0))
                    .map_err(|error| error.to_string())?;
                let pages: u64 = db
                    .pragma_query_value(None, "max_page_count", |row| row.get(0))
                    .map_err(|error| error.to_string())?;
                if mode != "delete" || page != 4096 || pages != 3072 {
                    return Err("Diagnostic backing limits could not be established".into());
                }
                for (pragma, expected) in [
                    ("cache_size", -256i64),
                    ("mmap_size", 0),
                    ("journal_size_limit", 0),
                    ("temp_store", 2),
                ] {
                    let actual: i64 = db
                        .pragma_query_value(None, pragma, |row| row.get(0))
                        .map_err(|error| error.to_string())?;
                    if actual != expected {
                        return Err(format!(
                            "Diagnostic backing {pragma} limit could not be established"
                        ));
                    }
                }
            } else {
                // Only the creating process uses this cache, including when a
                // retained helper serves a successor daemon. An OS crash ends
                // that process, so syncing cannot protect a future reader.
                db.pragma_update(None, "synchronous", "OFF")
                    .map_err(|error| error.to_string())?;
                let mode: String = db
                    .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
                    .map_err(|error| error.to_string())?;
                if mode != "wal" {
                    return Err("Transcript cache requires SQLite WAL mode".into());
                }
                db.execute_batch(&format!("PRAGMA cache_size=-{}; PRAGMA wal_autocheckpoint=256; PRAGMA journal_size_limit=1048576; PRAGMA busy_timeout=0; PRAGMA foreign_keys=ON;", PAGE_CACHE_BYTES / 1024)).map_err(|error| error.to_string())?;
                // A drop discards the files, so there is no reason to copy the
                // last WAL pages into the soon-to-be-deleted database.
                db.set_db_config(
                    rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
                    true,
                )
                .map_err(|error| error.to_string())?;
            }
            db.execute_batch("CREATE TABLE items(id TEXT PRIMARY KEY, ordinal INTEGER UNIQUE NOT NULL, metadata BLOB NOT NULL, len0 INTEGER NOT NULL, len1 INTEGER NOT NULL, len2 INTEGER NOT NULL, spans BLOB NOT NULL);
                CREATE TABLE chunks(id TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE, field INTEGER NOT NULL, position INTEGER NOT NULL, data BLOB NOT NULL, PRIMARY KEY(id,field,position));").map_err(|e| e.to_string())?;
            db.execute_batch(file_changes::SCHEMA)
                .map_err(|e| e.to_string())?;
            db.execute_batch(text_copy::SCHEMA)
                .map_err(|e| e.to_string())?;
            let copy_cache = uuid::Uuid::new_v4();
            db.execute(
                "INSERT INTO copy_cache VALUES(?1)",
                [copy_cache.as_bytes().as_slice()],
            )
            .map_err(|e| e.to_string())?;
            Ok(Self {
                diagnostics: Default::default(),
                copy_cache,
                copy_revision: 0,
                copy_projection: Default::default(),
                presented_cursors: Vec::new(),
                file_revision: 0,
                child_file_ordinal: 0,
                child_files_seen: false,
                file_index_incomplete: false,
                file_history_incomplete: false,
                file_keys: 0,
                applied_files: 0,
                file_cwd: None,
                presented_file_changes: None,
                db,
                reader: CacheReader {
                    path,
                    epoch: Arc::default(),
                    #[cfg(test)]
                    receipt_reads: Arc::default(),
                },
                directory,
                retained_directory: None,
                end: None,
                first: None,
                newest: None,
                reaches_end: false,
                middle: None,
                forward: None,
                slide: None,
                paging: false,
                reading: Reading::Newest,
                cached_earlier: false,
                provider_earlier: false,
                provider_unfetched: None,
                provider_floor: None,
                item_count: 0,
                window_rank: HistoryRank::default(),
                provider_rank: HistoryRank::default(),
                pending_earlier: None,
                pending_pivot: None,
                room: false,
                fill: Fill::Idle,
                latest_boundary: None,
                opening_history_end: None,
                startup_receipt_retries: HashSet::new(),
                dirty: true,
                changed: Some(Default::default()),
                following: Default::default(),
                presented_generation: None,
                presentation: None,
                presented_children: Default::default(),
                pending_append: None,
                pending_append_warning: None,
                naming_session: None,
                opening_title: None,
                opening_history_complete: false,
                history_opening: None,
                #[cfg(test)]
                after_history_item_commit: None,
            })
        }
    }
    /// A single large transaction can grow the WAL past the autocheckpoint
    /// size; truncate it now rather than at the next write. Best-effort: the
    /// writer has no busy timeout, so a
    /// checkpoint blocked by a reader returns at once and the next write
    /// retries it.
    fn trim_wal(&self) {
        if fs::metadata(self.directory.path.join("transcript.sqlite-wal"))
            .is_ok_and(|wal| wal.len() > WAL_LIMIT)
        {
            let _ = self.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        }
    }
    /// Checkpoints and empties the WAL. Best-effort, like [`Self::trim_wal`]:
    /// a reader holding a snapshot makes it return at once, and the next
    /// trim or settled turn retries.
    fn release_wal(&self) {
        if fs::metadata(self.directory.path.join("transcript.sqlite-wal"))
            .is_ok_and(|wal| wal.len() > 0)
        {
            let _ = self.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        }
    }
    /// Returns what an idle chat holds in memory besides the file itself: the
    /// WAL, and the page cache, whose pages are copies of the file's. The
    /// cache is shared by the process, so this also drops other connections'
    /// unused pages; they reload cheaply from the file when next needed.
    fn settle(&self) {
        self.release_wal();
        let _ = self.db.execute_batch("PRAGMA shrink_memory");
    }
    fn exists(&self, id: &str) -> Result<bool, StoreError> {
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM items WHERE id=?1)",
                [id],
                |row| row.get(0),
            )
            .map_err(StoreError::from)
    }
    /// Every unbounded field becomes a byte-addressed chunk, so the serialized item
    /// holds identity alone. Returns a non-fatal warning instead of an error when an
    /// item's identity still cannot be cached intact: a single unrepresentable item
    /// must never end the conversation.
    pub(super) fn put(&mut self, item: Item, older: bool) -> Result<Option<String>, String> {
        self.put_inner(item, older).map_err(String::from)
    }
    fn put_inner(&mut self, item: Item, older: bool) -> Result<Option<String>, StoreError> {
        let origin = if older {
            ItemOrigin::History
        } else {
            ItemOrigin::Live
        };
        self.put_at(item, origin, None).map(|(warning, _)| warning)
    }
    fn put_at(
        &mut self,
        item: Item,
        origin: ItemOrigin,
        assigned: Option<i64>,
    ) -> Result<(Option<String>, bool), StoreError> {
        let (warning, written) = self.write_item_at(item, origin, assigned)?;
        let changed = written.is_some();
        if let Some(write) = written {
            self.account_item_write(&write);
            if let Some(error) = write.index_error {
                return Err(error);
            }
            self.changed(&write.id);
            self.dirty = true;
            #[cfg(test)]
            if origin != ItemOrigin::Live
                && let Some(observe) = self.after_history_item_commit.take()
            {
                observe();
            }
        }
        Ok((warning, changed))
    }

    /// Writes the row, body and indexes. The caller publishes the resident
    /// changes after its transaction commits.
    fn write_item_at(
        &mut self,
        mut item: Item,
        origin: ItemOrigin,
        assigned: Option<i64>,
    ) -> Result<(Option<String>, Option<ItemWrite>), StoreError> {
        let older = origin != ItemOrigin::Live;
        let previous: Option<(i64, Vec<u8>, i64)> = self
            .db
            .query_row(
                "SELECT ordinal,metadata,len0 FROM items WHERE id=?1",
                [&item.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if origin == ItemOrigin::RecognizedReceipt && previous.is_none() {
            return Ok((None, None));
        }
        if older && let Some((_, metadata, input_bytes)) = &previous {
            let cached: Item = postcard::from_bytes(metadata)?;
            // Completing the pending saved record supplies an outcome for a
            // call whose status was provisional when the transcript opened.
            let settles_tail = matches!(
                origin,
                ItemOrigin::RecoveredTail {
                    settles_tools: true
                }
            ) && matches!(
                cached.content.status(),
                Some(ToolStatus::Running | ToolStatus::Stopped)
            ) && item
                .content
                .status()
                .is_some_and(|status| status != ToolStatus::Running);
            // Ordinary history overlap can classify only a completed
            // fallback whose outcome already matches the stored row.
            let unclassified = matches!(&cached.content, ItemContent::Tool { name, input, status, .. }
                if name == "Tool" && input.is_empty() && *input_bytes == 0 && *status != ToolStatus::Running);
            let classified = match &item.content {
                ItemContent::Tool { name, input, .. } => {
                    !name.is_empty() && (name != "Tool" || !input.is_empty())
                }
                ItemContent::Changes { .. } | ItemContent::Command { .. } => true,
                _ => false,
            };
            let classifies_fallback =
                unclassified && classified && cached.content.status() == item.content.status();
            let recognizes_receipt = origin == ItemOrigin::RecognizedReceipt
                && matches!(
                    cached.content,
                    ItemContent::Text {
                        thinking: false,
                        ..
                    }
                )
                && matches!(item.content, ItemContent::Delivery { .. });
            if cached.id != item.id
                || cached.role != item.role
                || !(settles_tail || classifies_fallback || recognizes_receipt)
            {
                return Ok((None, None));
            }
        }
        // An adapter cannot know wall-clock time, so a live observation is
        // stamped where the daemon actually sees it. Replayed history is not
        // something the daemon just watched happen, so it keeps whatever the
        // provider supplied.
        if !older {
            item.at = observed_at();
            item.started_at = item.at;
        }
        let mut preserve_input = false;
        if let Some((_, metadata, _)) = &previous {
            let old: Item = postcard::from_bytes(metadata)?;
            item.started_at = old.started_at.or(old.at).or(item.started_at);
            if older {
                item.at = item.at.or(old.at);
            } else if matches!(old.content, ItemContent::Delivery { .. })
                && matches!(item.content, ItemContent::Delivery { .. })
            {
                // A delivery arrives once. Its row rewritten later, as a
                // report whose text the provider gives after its heading,
                // still arrived when it first did.
                item.at = old.at.or(item.at);
            }
            if let (
                ItemContent::Tool { name, input, .. },
                ItemContent::Tool { name: old_name, .. },
            ) = (&mut item.content, old.content)
            {
                if name.is_empty() {
                    *name = old_name;
                }
                preserve_input = input.is_empty();
            }
        }
        let mut warning = None;
        if let ItemContent::Image {
            path, description, ..
        } = &mut item.content
            && path.starts_with("data:")
        {
            match self.image_file(path) {
                Ok(file) => *path = file,
                Err(error) => {
                    path.clear();
                    *description = format!("Image unavailable: {error}");
                    warning = Some(error);
                }
            }
        }
        // A change set's patches are one body, end to end, and each one's
        // length is kept beside it so that a part of the body can be given
        // back to the files it belongs to.
        let mut spans: Vec<usize> = Vec::new();
        let (mut body0, body1, body2) = match &mut item.content {
            ItemContent::Text { text, .. } => (std::mem::take(text), String::new(), String::new()),
            // A delivery's body is as unbounded as prose; who sent it is identity.
            ItemContent::Delivery { body, .. } => {
                (std::mem::take(body), String::new(), String::new())
            }
            // A command's output is the only field of it that grows without a
            // bound; its label, argv and directory are identity.
            ItemContent::Command { output, .. } => {
                (std::mem::take(output), String::new(), String::new())
            }
            // A file's patch is as unbounded as the file: a write's is the
            // whole of what was written.
            ItemContent::Changes { changes, .. } => {
                let patches: Vec<String> = changes
                    .iter_mut()
                    .map(|change| std::mem::take(&mut change.diff))
                    .collect();
                spans = patches.iter().map(String::len).collect();
                (patches.concat(), String::new(), String::new())
            }
            // A search snippet sits inside a vector with nothing kept of
            // where it starts, so it stays in the item and `shrink` bounds it
            // instead.
            ItemContent::WebSearch { .. } => (String::new(), String::new(), String::new()),
            ItemContent::Tool { input, output, .. } => {
                (std::mem::take(input), std::mem::take(output), String::new())
            }
            // Descriptions and provider paths can grow; inline bytes have
            // already become a short private path above.
            ItemContent::Image {
                description, path, ..
            } => (
                std::mem::take(description),
                String::new(),
                std::mem::take(path),
            ),
        };
        let ordinal = match &previous {
            Some((ordinal, _, _)) => *ordinal,
            None => match assigned {
                Some(ordinal) => ordinal,
                None => self.edge_ordinals(older, 1)?[0],
            },
        };
        let mut metadata = postcard::to_stdvec(&item)?;
        let shortened = metadata.len() > METADATA_LIMIT;
        if shortened {
            // Every identity field a provider controls is trimmed rather than
            // dropping a turn of the conversation.
            shrink(&mut item.content);
            if let ItemContent::Changes { changes, .. } = &item.content {
                // The files that were dropped take their patches with them.
                spans.truncate(changes.len());
                body0.truncate(spans.iter().sum());
            }
            metadata = postcard::to_stdvec(&item)?;
            warning = Some(format!(
                "Provider item {} exceeded the 64 KiB identity budget and was shortened to fit",
                brief(&item.id)
            ));
        }
        if metadata.len() > METADATA_LIMIT {
            if matches!(&item.content, ItemContent::Changes { .. }) {
                self.with_file_index(|store| {
                    store.file_index_incomplete = true;
                    store.files_removed(std::slice::from_ref(&item.id))
                })?;
            }
            return Ok((
                Some(format!(
                    "Provider item {} exceeds the 64 KiB identity budget and was not cached",
                    brief(&item.id)
                )),
                None,
            ));
        }
        let len0 = if preserve_input {
            previous.as_ref().map_or(0, |(_, _, length)| *length)
        } else {
            body0.len() as i64
        };
        let copy_body = text_copy::copy_field(&item).map(|field| {
            (
                field,
                if field == 0 {
                    body0.as_str()
                } else {
                    body1.as_str()
                },
            )
        });
        let copy_prefix = match copy_body {
            Some((_, body)) => self.copy_parent_prefix(&item.id, body)?,
            None => false,
        };
        let (copy_invalidated, indexed) = self.with_file_index(|store| {
            let db = &store.db;
            let encoded_spans = postcard::to_stdvec(&spans)?;
            db.execute("INSERT INTO items VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(id) DO UPDATE SET metadata=excluded.metadata,len0=excluded.len0,len1=excluded.len1,len2=excluded.len2,spans=excluded.spans", params![item.id,ordinal,metadata,len0,body1.len() as i64,body2.len() as i64,encoded_spans])?;
            if preserve_input {
                db.execute("DELETE FROM chunks WHERE id=?1 AND field=1", [&item.id])?;
            } else {
                db.execute("DELETE FROM chunks WHERE id=?1", [&item.id])?;
                insert_body(db, &item.id, 0, 0, &body0)?;
            }
            insert_body(db, &item.id, 1, 0, &body1)?;
            insert_body(db, &item.id, 2, 0, &body2)?;
            let copy_invalidated = Self::copy_parent_put(
                db,
                &item.id,
                copy_body.map(|(field, body)| (field, body.len())),
                copy_prefix,
            )?;
            let indexed = store.with_file_index(|store| {
                if shortened && matches!(&item.content, ItemContent::Changes { .. }) {
                    store.file_index_incomplete = true;
                    store.files_removed(std::slice::from_ref(&item.id))
                } else {
                    store.index_file_item(&item, "", ordinal, older, &body0, &spans)
                }
            });
            if indexed.is_err() {
                // Copy authority commits with its replacement body even
                // when indexing fails. Do not serve old edit cursors over
                // those new chunks.
                store.db.execute("UPDATE file_metadata SET valid=0", [])?;
            }
            Ok((copy_invalidated, indexed))
        })?;
        let write = ItemWrite {
            id: item.id,
            ordinal,
            inserted: previous.is_none(),
            copy_invalidated,
            index_error: indexed.err(),
        };
        Ok((warning, Some(write)))
    }

    fn account_item_write(&mut self, write: &ItemWrite) {
        if write.copy_invalidated {
            self.copy_revision = self.copy_revision.wrapping_add(1);
        }
        if write.inserted {
            self.item_count += 1;
            self.window_rank.inserted(write.ordinal);
            self.provider_rank.inserted(write.ordinal);
        }
    }

    fn ordinal(&self, id: &str) -> Result<Option<i64>, StoreError> {
        self.db
            .prepare_cached("SELECT ordinal FROM items WHERE id=?1")?
            .query_row([id], |row| row.get(0))
            .optional()
            .map_err(StoreError::from)
    }

    fn spaced(left: Option<i64>, right: Option<i64>, count: usize) -> Option<Vec<i64>> {
        let count = i128::try_from(count).ok()?;
        let stride = i128::from(ORDINAL_STRIDE);
        let (start, step) = match (left, right) {
            (Some(left), Some(right)) => {
                let step = (i128::from(right) - i128::from(left)) / (count + 1);
                (i128::from(left), step)
            }
            (Some(left), None) => (i128::from(left), stride),
            (None, Some(right)) => (i128::from(right) - stride * (count + 1), stride),
            (None, None) => (0, stride),
        };
        if step <= 0 {
            return None;
        }
        (1..=count)
            .map(|index| {
                let ordinal = start + index * step;
                (ordinal.abs() <= i128::from(ORDINAL_LIMIT)).then_some(ordinal as i64)
            })
            .collect()
    }

    fn edge_ordinals(&mut self, earlier: bool, count: usize) -> Result<Vec<i64>, StoreError> {
        for _ in 0..2 {
            let edge: Option<i64> = self.db.query_row(
                if earlier {
                    "SELECT MIN(ordinal) FROM items"
                } else {
                    "SELECT MAX(ordinal) FROM items"
                },
                [],
                |row| row.get(0),
            )?;
            if let Some(ordinals) = Self::spaced(
                (!earlier).then_some(edge).flatten(),
                earlier.then_some(edge).flatten(),
                count,
            ) {
                return Ok(ordinals);
            }
            self.rebalance()?;
        }
        Err("Transcript item order exceeds cache capacity".into())
    }

    fn history_ordinals(
        &mut self,
        before: Option<&str>,
        after: Option<&str>,
        count: usize,
    ) -> Result<Vec<i64>, StoreError> {
        if before.is_none() && after.is_none() {
            return self.edge_ordinals(true, count);
        }
        for _ in 0..2 {
            let bounds = if let Some(id) = before {
                let right = self.ordinal(id)?.ok_or("History anchor disappeared")?;
                let left = self.db.query_row(
                    "SELECT MAX(ordinal) FROM items WHERE ordinal<?1",
                    [right],
                    |row| row.get(0),
                )?;
                (left, Some(right))
            } else {
                let left = self
                    .ordinal(after.unwrap())?
                    .ok_or("History anchor disappeared")?;
                let right = self.db.query_row(
                    "SELECT MIN(ordinal) FROM items WHERE ordinal>?1",
                    [left],
                    |row| row.get(0),
                )?;
                (Some(left), right)
            };
            if let Some(ordinals) = Self::spaced(bounds.0, bounds.1, count) {
                return Ok(ordinals);
            }
            self.rebalance()?;
        }
        Err("Transcript history cannot be ordered between its anchors".into())
    }

    fn latest_ordinals(&mut self, count: usize) -> Result<Vec<i64>, StoreError> {
        if self.latest_boundary.is_none() {
            return self.edge_ordinals(false, count);
        }
        for _ in 0..2 {
            let left: Option<i64> = match self.latest_boundary {
                Some(LatestBoundary::After(ordinal)) => self.db.query_row(
                    "SELECT MAX(ordinal) FROM items WHERE ordinal<=?1",
                    [ordinal],
                    |row| row.get(0),
                )?,
                _ => None,
            };
            let right: Option<i64> = self.db.query_row(
                "SELECT MIN(ordinal) FROM items WHERE ordinal>?1",
                [left.unwrap_or(i64::MIN)],
                |row| row.get(0),
            )?;
            if let Some(ordinals) = Self::spaced(left, right, count) {
                return Ok(ordinals);
            }
            self.rebalance()?;
        }
        Err("Transcript latest page cannot be ordered before live output".into())
    }

    /// Rebalance only when repeated insertion has exhausted an integer gap.
    /// The temporary range is disjoint from every normally allocated ordinal,
    /// so UNIQUE stays enforced through both phases of the atomic update.
    fn rebalance(&mut self) -> Result<(), StoreError> {
        let transaction = self.db.transaction()?;
        transaction.execute_batch("CREATE TEMP TABLE ordinal_remap(old INTEGER PRIMARY KEY, temporary INTEGER UNIQUE NOT NULL, new INTEGER UNIQUE NOT NULL);")?;
        let count: i64 =
            transaction.query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))?;
        if count > ORDINAL_LIMIT / ORDINAL_STRIDE {
            return Err("Transcript item order exceeds cache capacity".into());
        }
        transaction.execute("INSERT INTO ordinal_remap SELECT ordinal,?1+ROW_NUMBER() OVER(ORDER BY ordinal),?2*ROW_NUMBER() OVER(ORDER BY ordinal) FROM items", params![i64::MIN, ORDINAL_STRIDE])?;
        let remap = |cursor: Option<Cursor>| -> Result<Option<Cursor>, StoreError> {
            cursor
                .map(|(ordinal, part)| {
                    let mapped = transaction
                        .query_row(
                            "SELECT new FROM ordinal_remap WHERE old=?1",
                            [ordinal],
                            |row| row.get(0),
                        )
                        .optional()?;
                    Ok(mapped.map(|ordinal| (ordinal, part)))
                })
                .transpose()
                .map(Option::flatten)
        };
        let (end, first, newest, middle, forward, pending_earlier, pending_pivot) = (
            remap(self.end)?,
            remap(self.first)?,
            remap(self.newest)?,
            remap(self.middle)?,
            remap(self.forward)?,
            remap(self.pending_earlier)?,
            remap(self.pending_pivot)?,
        );
        let reading = match self.reading {
            Reading::Held { from } => Reading::Held { from: remap(from)? },
            Reading::Newest => Reading::Newest,
        };
        let slide = match self.slide {
            Some(Slide::Earlier { from }) => remap(Some(from))?.map(|from| Slide::Earlier { from }),
            Some(Slide::Later { from }) => remap(Some(from))?.map(|from| Slide::Later { from }),
            None => None,
        };
        let latest_boundary = match self.latest_boundary {
            Some(LatestBoundary::After(ordinal)) => {
                let mapped: Option<i64> = transaction.query_row(
                    "SELECT MAX(new) FROM ordinal_remap WHERE old<=?1",
                    [ordinal],
                    |row| row.get(0),
                )?;
                Some(mapped.map_or(LatestBoundary::BeforeAll, LatestBoundary::After))
            }
            boundary => boundary,
        };
        let remap_floor = |ordinal| {
            transaction.query_row(
                "SELECT COALESCE(MIN(CASE WHEN old>=?1 THEN new END), MAX(new)+1)
                 FROM ordinal_remap",
                [ordinal],
                |row| row.get::<_, Option<i64>>(0),
            )
        };
        let opening_history_end = self
            .opening_history_end
            .as_ref()
            .map(|(id, ordinal)| {
                remap_floor(*ordinal).map(|mapped| (id.clone(), mapped.unwrap_or(i64::MIN)))
            })
            .transpose()?;
        let provider_floor = self.provider_floor.map(remap_floor).transpose()?.flatten();
        transaction.execute_batch("UPDATE items SET ordinal=(SELECT temporary FROM ordinal_remap WHERE old=items.ordinal);
            UPDATE items SET ordinal=(SELECT new FROM ordinal_remap WHERE temporary=items.ordinal);
            UPDATE file_edits SET ordinal=(SELECT new FROM ordinal_remap WHERE old=file_edits.ordinal) WHERE source='';
            DROP TABLE ordinal_remap;")?;
        transaction.execute(
            "UPDATE file_totals SET revision=?1 WHERE source=''",
            [self.file_revision.saturating_add(1)],
        )?;
        let revision = self.file_revision.saturating_add(1);
        transaction.execute("UPDATE file_metadata SET revision=?1", [revision])?;
        transaction.commit()?;
        self.file_revision = revision;
        self.presented_cursors.clear();
        self.end = end;
        self.first = first;
        self.newest = newest;
        self.middle = middle;
        self.forward = forward;
        self.slide = slide;
        self.reading = reading;
        self.pending_earlier = pending_earlier;
        self.pending_pivot = pending_pivot;
        self.latest_boundary = latest_boundary;
        self.opening_history_end = opening_history_end;
        self.provider_floor = provider_floor;
        self.window_rank = HistoryRank::default();
        self.provider_rank = HistoryRank::default();
        self.dirty = true;
        Ok(())
    }

    fn merge_history(
        &mut self,
        items: Vec<Item>,
        earlier: bool,
        mut after: Option<String>,
        origin: ItemOrigin,
    ) -> Result<Vec<String>, StoreError> {
        let mut run = Vec::new();
        let mut warnings = Vec::new();
        for item in items {
            if let Some(ordinal) = self.ordinal(&item.id)? {
                // A recovered result can update a tool invoked well before
                // the tail. New rows from that record still belong at the tail.
                if !matches!(origin, ItemOrigin::RecoveredTail { .. }) {
                    if !run.is_empty() {
                        let ordinals =
                            self.history_ordinals(Some(&item.id), after.as_deref(), run.len())?;
                        for (item, ordinal) in run.drain(..).zip(ordinals) {
                            if let (Some(warning), _) = self.put_at(item, origin, Some(ordinal))? {
                                warnings.push(warning);
                            }
                        }
                    }
                    after = Some(item.id.clone());
                }
                // Keep the existing ordinal even when the recovered tail
                // settles a tool or replay classifies a fallback row.
                if let (Some(warning), _) = self.put_at(item, origin, Some(ordinal))? {
                    warnings.push(warning);
                }
            } else {
                run.push(item);
            }
        }
        if !run.is_empty() {
            let ordinals = if after.is_none() {
                if earlier {
                    self.edge_ordinals(true, run.len())?
                } else {
                    self.latest_ordinals(run.len())?
                }
            } else {
                self.history_ordinals(None, after.as_deref(), run.len())?
            };
            for (item, ordinal) in run.into_iter().zip(ordinals) {
                if let (Some(warning), _) = self.put_at(item, origin, Some(ordinal))? {
                    warnings.push(warning);
                }
            }
        }
        Ok(warnings)
    }

    pub(super) fn append_history(
        &mut self,
        mut append: super::super::protocol::HistoryAppend,
    ) -> Result<Vec<String>, String> {
        self.flush_append()?;
        for item in &mut append.items {
            crate::chat::recognize_internal_prompt(item);
        }
        let after = if let Some(id) = append.after {
            if self.ordinal(&id)?.is_some() {
                Some(id)
            } else if let Some((_, ordinal)) = self
                .opening_history_end
                .as_ref()
                .filter(|(opening, _)| opening == &id)
            {
                // A live row can reuse the deleted anchor's ordinal.
                self.db
                    .query_row(
                        "SELECT id FROM items WHERE ordinal<?1 ORDER BY ordinal DESC LIMIT 1",
                        [ordinal],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?
            } else {
                None
            }
        } else {
            None
        };
        // Replay can find a live row by its stable ID even if the adapter's
        // short-lived carrier cache no longer remembers having emitted it.
        let order = append
            .items
            .iter()
            .map(|item| item.id.clone())
            .chain(append.relocate)
            .collect();
        let origin = ItemOrigin::RecoveredTail {
            settles_tools: append.settles_tools,
        };
        let warnings = self.merge_history(append.items, true, after.clone(), origin)?;
        self.relocate_tail_rows(after.as_deref(), order)?;
        self.trim_wal();
        Ok(warnings)
    }

    fn relocate_tail_rows(
        &mut self,
        after: Option<&str>,
        ids: Vec<String>,
    ) -> Result<(), StoreError> {
        let anchor = after.map(|id| self.ordinal(id)).transpose()?.flatten();
        let after = after.filter(|_| anchor.is_some());
        let anchor = anchor.unwrap_or(i64::MIN);
        let mut seen = HashSet::new();
        let mut rows = Vec::new();
        for id in &ids {
            if seen.insert(id)
                && let Some(ordinal) = self.ordinal(id)?
                && ordinal > anchor
            {
                rows.push((id, ordinal));
            }
        }
        let following = self
            .db
            .prepare_cached("SELECT ordinal FROM items WHERE ordinal>?1 ORDER BY ordinal LIMIT ?2")?
            .query_map(params![anchor, rows.len()], |row| row.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        if rows.iter().map(|(_, ordinal)| *ordinal).eq(following) {
            return Ok(());
        }
        let ordinals = self.history_ordinals(None, after, rows.len())?;
        let transaction = self.db.transaction()?;
        let mut moved = HashMap::new();
        let revision = self.file_revision.saturating_add(1);
        let mut files_moved = false;
        for ((id, _), ordinal) in rows.iter().zip(ordinals) {
            // history_ordinals can rebalance the Store before assigning the
            // new positions. Read the old position in the same transaction.
            let previous =
                transaction.query_row("SELECT ordinal FROM items WHERE id=?1", [id], |row| {
                    row.get::<_, i64>(0)
                })?;
            transaction.execute(
                "UPDATE items SET ordinal=?2 WHERE id=?1",
                params![id, ordinal],
            )?;
            moved.insert(previous, ordinal);
            if transaction.execute(
                "UPDATE file_edits SET ordinal=?2 WHERE source='' AND item_id=?1",
                params![id, ordinal],
            )? != 0
            {
                transaction.execute(
                    "UPDATE file_totals SET revision=?2 WHERE source='' AND path IN
                     (SELECT path FROM file_edits WHERE source='' AND item_id=?1)",
                    params![id, revision],
                )?;
                files_moved = true;
            }
        }
        if files_moved {
            transaction.execute("UPDATE file_metadata SET revision=?1", [revision])?;
        }
        transaction.commit()?;
        if files_moved {
            self.file_revision = revision;
        }

        let remap =
            |(ordinal, part): Cursor| (moved.get(&ordinal).copied().unwrap_or(ordinal), part);
        for cursor in [
            &mut self.end,
            &mut self.first,
            &mut self.newest,
            &mut self.middle,
            &mut self.forward,
            &mut self.pending_earlier,
            &mut self.pending_pivot,
        ] {
            *cursor = cursor.map(remap);
        }
        if let Reading::Held { from } = &mut self.reading {
            *from = from.map(remap);
        }
        self.slide = self.slide.map(|slide| match slide {
            Slide::Earlier { from } => Slide::Earlier { from: remap(from) },
            Slide::Later { from } => Slide::Later { from: remap(from) },
        });
        self.window_rank = HistoryRank::default();
        self.provider_rank = HistoryRank::default();
        for (id, _) in rows {
            self.changed(id);
        }
        self.dirty = true;
        Ok(())
    }

    /// Rewrite only rows still present after a receipt retry, preserving their
    /// position and timestamps. Publish the replacement through the normal
    /// transcript and copy-source invalidation paths.
    pub(super) fn replace_recognized_receipt(&mut self, item: Item) -> Result<bool, String> {
        let (_, changed) = self.put_at(item, ItemOrigin::RecognizedReceipt, None)?;
        if changed {
            self.trim_wal();
        }
        Ok(changed)
    }

    /// Notification labels only need the sender and summary from the cached row.
    pub(super) fn recognized_receipt_content(&self, id: &str) -> Option<ItemContent> {
        let item = self
            .db
            .query_row("SELECT metadata FROM items WHERE id=?1", [id], |row| {
                let bytes = row.get_ref(0)?.as_blob()?;
                Ok(postcard::from_bytes::<Item>(bytes).ok())
            })
            .ok()
            .flatten()?;
        (item.role == Role::User && matches!(item.content, ItemContent::Delivery { .. }))
            .then_some(item.content)
    }

    /// Returns the events the store does not own, plus any non-fatal warning raised
    /// while caching. Warnings are events, never errors: the caller must stay alive.
    /// Runtime consumers retain the existing diagnostic-only interface.
    pub fn apply(&mut self, event: Event) -> Result<Vec<Event>, String> {
        self.apply_inner(event).map_err(String::from)
    }

    /// Cagents is about to send one ACP prompt for these queued drafts. Never
    /// make a prefix visible or count it as delivered when a later item fails.
    pub(super) fn apply_queued_turn(
        &mut self,
        events: Vec<Event>,
        mut observe: impl FnMut(&Event),
    ) -> Result<(Vec<crate::chat::QueuedMessage>, Vec<Event>, Vec<String>), String> {
        let mut events = events.into_iter();
        let Some(Event::QueueChanged(queue)) = events.next() else {
            return Err("Missing queue update for the ACP queued turn".into());
        };
        self.flush_append()?;
        let count = events
            .as_slice()
            .iter()
            .filter(|event| matches!(event, Event::Item(_)))
            .count();
        // Rebalancing has its own transaction and cursor updates.
        let mut ordinals = self.edge_ordinals(false, count)?.into_iter();
        let opening_title = self.opening_title.clone();
        let history_opening = self.history_opening.clone();
        let result = self.with_file_index(|store| {
            let mut writes = Vec::with_capacity(count);
            let mut projected = Vec::new();
            for mut event in events {
                if let Event::Item(item) = &mut event {
                    crate::chat::recognize_internal_prompt(item);
                    store.observe_opening(&event, &mut projected);
                }
                observe(&event);
                match event {
                    Event::Item(item) => {
                        let (warning, written) =
                            store.write_item_at(item, ItemOrigin::Live, ordinals.next())?;
                        if let Some(mut write) = written {
                            if let Some(error) = write.index_error.take() {
                                return Err(error);
                            }
                            writes.push(write);
                        }
                        if let Some(warning) = warning {
                            projected.push(nonfatal(warning));
                        }
                    }
                    Event::TurnStarted | Event::Status { .. } => {
                        projected.push(event);
                    }
                    _ => return Err("Unexpected event while projecting an ACP queued turn".into()),
                }
            }
            Ok((writes, projected))
        });
        let (writes, mut projected) = match result {
            Ok(result) => result,
            Err(error) => {
                self.opening_title = opening_title;
                self.history_opening = history_opening;
                return Err(error.into());
            }
        };
        let item_ids = writes
            .into_iter()
            .map(|write| {
                self.account_item_write(&write);
                self.changed(&write.id);
                self.dirty = true;
                write.id
            })
            .collect();
        if let Some(warning) = self.pending_append_warning.take() {
            projected.insert(0, nonfatal(warning));
        }
        self.trim_wal();
        Ok((queue, projected, item_ids))
    }

    /// Startup preserves whether a private-cache failure can be repaired
    /// without changing the provider event or launch identity.
    pub(super) fn apply_for_start(
        &mut self,
        event: Event,
    ) -> Result<Vec<Event>, crate::chat::protocol::SetupError> {
        self.apply_inner(event).map_err(Into::into)
    }

    fn set_file_history_incomplete(&mut self, incomplete: bool) -> Result<(), StoreError> {
        if self.file_history_incomplete == incomplete {
            return Ok(());
        }
        self.with_file_index(|store| {
            store.file_history_incomplete = incomplete;
            Ok(())
        })
    }

    fn clear_opening(&mut self) {
        self.opening_title = None;
        self.opening_history_complete = false;
        self.history_opening = None;
    }

    fn observe_opening(&mut self, event: &Event, out: &mut Vec<Event>) {
        use crate::chat::OpeningTitle;
        match event {
            Event::Reset { .. } => {
                self.naming_session = None;
                self.clear_opening();
            }
            Event::Session { id, .. } if self.naming_session.as_ref() != Some(id) => {
                if self.naming_session.replace(id.clone()).is_some() {
                    self.clear_opening();
                }
            }
            Event::OpeningTitle(title) => self.opening_title = Some(title.clone()),
            _ => {}
        }
        if self
            .opening_title
            .as_ref()
            .is_some_and(|title| !title.provisional())
        {
            return;
        }
        let previous = self.opening_title.clone();
        match event {
            Event::OpeningHistoryComplete => self.opening_history_complete = true,
            Event::Item(item) if self.opening_history_complete => {
                OpeningTitle::observe(&mut self.opening_title, item);
            }
            Event::History {
                items, has_earlier, ..
            }
            | Event::LatestHistory {
                items, has_earlier, ..
            } => {
                let mut page_opening = None;
                for item in items {
                    OpeningTitle::observe(&mut page_opening, item);
                    if page_opening
                        .as_ref()
                        .is_some_and(|title| !title.provisional())
                    {
                        break;
                    }
                }
                // Earlier pages prepend, while refreshed latest pages can only
                // add candidates after those we've already seen.
                let cached = self.history_opening.take();
                self.history_opening = if matches!(event, Event::History { .. }) {
                    prefer_opening(page_opening, cached)
                } else {
                    prefer_opening(cached, page_opening)
                };
                self.opening_history_complete |= !has_earlier;
            }
            _ => return,
        }
        if self.opening_history_complete {
            self.opening_title =
                prefer_opening(self.opening_title.take(), self.history_opening.take());
        }
        if self.opening_title != previous
            && let Some(title) = &self.opening_title
        {
            out.push(Event::OpeningTitle(title.clone()));
        }
    }

    fn apply_inner(&mut self, event: Event) -> Result<Vec<Event>, StoreError> {
        let mut events = self.apply_event(event)?;
        if let Some(warning) = self.pending_append_warning.take() {
            events.insert(0, nonfatal(warning));
        }
        Ok(events)
    }

    fn apply_event(&mut self, mut event: Event) -> Result<Vec<Event>, StoreError> {
        self.diagnostics.observe(&mut event);
        // Built-in notes are recognized from their text alone. Any
        // lookup for a courier receipt must happen before entering Store.
        match &mut event {
            Event::Item(item) => {
                crate::chat::recognize_internal_prompt(item);
            }
            Event::History { items, .. } | Event::LatestHistory { items, .. } => {
                for item in items {
                    crate::chat::recognize_internal_prompt(item);
                }
            }
            _ => {}
        }
        if matches!(
            event,
            Event::SubagentItem { .. }
                | Event::SubagentItemsRemoved { .. }
                | Event::SubagentMerged { .. }
        ) {
            self.with_file_index(|store| store.index_child_event(&event))?;
        }
        let mut out = Vec::new();
        let can_keep_appending = match &event {
            Event::TextDelta { .. } | Event::ToolInputDelta { .. } => true,
            // Claude echoes this identity before each live fragment.
            Event::Session { id, title: None } if self.naming_session.as_ref() == Some(id) => self
                .pending_append
                .as_ref()
                .is_some_and(|pending| matches!(pending.kind, AppendKind::ToolInput { .. })),
            _ => false,
        };
        self.observe_opening(&event, &mut out);
        let earlier = matches!(&event, Event::History { .. });
        if !can_keep_appending {
            self.flush_append()?;
        }
        // Another request starts, so no error of the fill's can follow.
        if self.fill == Fill::Ended
            && matches!(
                &event,
                Event::HistoryLoading(true) | Event::LatestHistoryStarted
            )
        {
            self.fill = Fill::Unanswered;
        }
        match event {
            Event::OutputDelta { id, offset, delta } => {
                let cached: Option<(Vec<u8>, usize, usize)> = self
                    .db
                    .query_row(
                        "SELECT metadata,len0,len1 FROM items WHERE id=?1",
                        [&id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?;
                let Some((metadata, len0, len1)) = cached else {
                    // Oversized identities are deliberately refused by put_at
                    // without terminating the provider. Their later appends
                    // must preserve that same nonfatal cache boundary.
                    out.push(nonfatal(format!(
                        "Output for uncached provider item {} was not cached",
                        brief(&id)
                    )));
                    return Ok(out);
                };
                let mut item: Item = postcard::from_bytes(&metadata)?;
                let (field, length) = match item.content {
                    ItemContent::Command { .. } => (0, len0),
                    ItemContent::Tool { .. } => (1, len1),
                    _ => return Err("Output delta names a non-tool item".into()),
                };
                if length != offset {
                    return Err("Output delta does not follow the cached output".into());
                }
                let at = observed_at();
                item.started_at = item.started_at.or(item.at).or(at);
                item.at = at;
                let metadata = postcard::to_stdvec(&item)?;
                let transaction = self.db.transaction()?;
                insert_body(&transaction, &id, field, offset as i64, &delta)?;
                let update = if field == 0 {
                    "UPDATE items SET len0=len0+?2,metadata=?3 WHERE id=?1"
                } else {
                    "UPDATE items SET len1=len1+?2,metadata=?3 WHERE id=?1"
                };
                transaction.execute(update, params![id, delta.len(), metadata])?;
                // The output is what Copy reads of a step, and grows in place.
                Self::copy_parent_append(&transaction, &id, delta.len())?;
                transaction.commit()?;
                self.changed(&id);
                self.dirty = true;
            }
            Event::Item(item) => {
                if let Some(warning) = self.put_inner(item, false)? {
                    out.push(nonfatal(warning));
                }
            }
            Event::ToolSettlement {
                parent,
                id,
                status,
                exit_code,
                mut detail,
            } => {
                use ToolSettlementDetail as Detail;
                let updated = matches!(detail, Some(Detail::EditApplied { updated: true, .. }));
                let replaces_edit = matches!(
                    detail,
                    Some(Detail::EditFailed { .. } | Detail::EditApplied { diff: Some(_), .. })
                );
                if let Some(parent) = parent {
                    let source = format!("c:{parent}");
                    if replaces_edit && let Some(mut item) = self.child_edit(&source, &id)? {
                        item.settle_tool(status, exit_code, detail, observed_at());
                        let replacement = Event::SubagentItem { id: parent, item };
                        self.with_file_index(|store| store.index_child_event(&replacement))?;
                        out.push(replacement);
                    } else {
                        self.with_file_index(|store| {
                            store.settle_file_item(&source, &id, status, updated)
                        })?;
                        out.push(Event::ToolSettlement {
                            parent: Some(parent),
                            id,
                            status,
                            exit_code,
                            detail,
                        });
                    }
                } else if let Some((metadata, body_bytes)) = self
                    .db
                    .query_row(
                        "SELECT metadata,len0 FROM items WHERE id=?1",
                        [&id],
                        |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?)),
                    )
                    .optional()?
                {
                    let mut item: Item = postcard::from_bytes(&metadata)?;
                    if matches!(&detail, Some(Detail::CommandSummary(summary)) if body_bytes != 0 || summary.is_empty())
                    {
                        detail = None;
                    }
                    let replaces_body = match (&detail, &item.content) {
                        (
                            Some(Detail::Output(_)),
                            ItemContent::Tool { .. } | ItemContent::Command { .. },
                        )
                        | (
                            Some(Detail::CommandSummary(_)),
                            ItemContent::Command {
                                action: CommandAction::Run,
                                ..
                            },
                        ) => true,
                        (Some(Detail::EditFailed { .. }), ItemContent::Changes { .. }) => true,
                        (
                            Some(Detail::EditApplied { diff: Some(_), .. }),
                            ItemContent::Changes { changes, .. },
                        ) => changes.len() == 1,
                        _ => false,
                    };
                    let changed = item.settle_tool(status, exit_code, detail, observed_at());
                    if replaces_body {
                        // The ordinary upsert keeps the row's ordinal and
                        // updates its output, copy and changes indexes together.
                        if let Some(warning) = self.put_inner(item, false)? {
                            out.push(nonfatal(warning));
                        }
                    } else if changed {
                        self.with_file_index(|store| {
                            store.settle_file_item("", &id, status, updated)?;
                            store.db.execute(
                                "UPDATE items SET metadata=?2 WHERE id=?1",
                                params![id, postcard::to_stdvec(&item)?],
                            )?;
                            Ok(())
                        })?;
                        self.changed(&id);
                        self.dirty = true;
                    }
                }
            }
            Event::OpeningHistoryComplete => {}
            Event::History {
                mut items,
                has_earlier,
                unfetched,
            }
            | Event::LatestHistory {
                mut items,
                has_earlier,
                unfetched,
            } => {
                if !earlier {
                    // A latest reread cannot satisfy an outstanding older
                    // cursor, including a deferred reread after RPC failure.
                    self.pending_earlier = None;
                    self.pending_pivot = None;
                }
                // Retained readers can see each committed item during the
                // merge. Publish partial coverage before the first write and
                // keep it through a failed merge. Paging follows the provider.
                if has_earlier || !items.is_empty() {
                    self.set_file_history_incomplete(true)?;
                }
                self.provider_earlier |= has_earlier;
                self.fill = Fill::Idle;
                let mut seen = std::collections::BTreeSet::new();
                items.retain(|item| seen.insert(item.id.clone()));
                let oldest = items.first().map(|item| item.id.clone());
                let opening_end = self
                    .opening_history_end
                    .is_none()
                    .then(|| items.last())
                    .flatten()
                    .map(|item| item.id.clone());
                let warnings = self.merge_history(items, earlier, None, ItemOrigin::History)?;
                if let Some(id) = opening_end {
                    self.opening_history_end = self.ordinal(&id)?.map(|ordinal| (id, ordinal));
                }
                self.set_file_history_incomplete(has_earlier)?;
                self.provider_earlier = has_earlier;
                if let Some(oldest) = oldest {
                    self.provider_floor = self.ordinal(&oldest)?;
                }
                self.provider_unfetched = unfetched.filter(|_| has_earlier);
                if !earlier {
                    self.latest_boundary = None;
                }
                if let Some(warning) = warnings.first() {
                    out.push(nonfatal(if warnings.len() > 1 {
                        format!("{warning} ({} replayed items affected)", warnings.len())
                    } else {
                        warning.clone()
                    }));
                }
                let pivot = self.pending_pivot.take();
                if let Some(first) = self.pending_earlier.take()
                    && self.db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM items WHERE ordinal<?1)",
                        [first.0],
                        |row| row.get::<_, bool>(0),
                    )?
                {
                    self.slide_earlier(first, pivot);
                }
                self.dirty = true;
                out.push(Event::HistoryRecovered);
            }
            Event::TextDelta {
                id,
                role,
                thinking,
                delta,
            } => {
                out.extend(
                    self.buffer_append(PendingAppend {
                        id,
                        kind: AppendKind::Text { role, thinking },
                        body: delta,
                        at: None,
                    })?
                    .map(nonfatal),
                );
                return Ok(out);
            }
            Event::ToolInputDelta { id, offset, delta } => {
                out.extend(
                    self.buffer_append(PendingAppend {
                        id,
                        kind: AppendKind::ToolInput { offset },
                        body: delta,
                        at: observed_at(),
                    })?
                    .map(nonfatal),
                );
                return Ok(out);
            }
            Event::ItemsRemoved { ids } => {
                let (copy_invalidated, removed) = self.with_file_index(|store| {
                    store.files_removed(&ids)?;
                    let mut invalidated = false;
                    let mut removed = 0;
                    for id in ids {
                        invalidated |= store
                            .db
                            .execute("DELETE FROM copy_sources WHERE item=?1", [&id])?
                            > 0;
                        removed += store.db.execute("DELETE FROM items WHERE id=?1", [&id])?;
                    }
                    Ok((invalidated, removed))
                })?;
                if removed > 0 {
                    self.item_count -= removed as u64;
                    self.window_rank = HistoryRank::default();
                    self.provider_rank = HistoryRank::default();
                }
                if copy_invalidated {
                    self.copy_revision = self.copy_revision.wrapping_add(1);
                }
                self.dirty = true;
            }
            Event::Reset { reason } => {
                self.invalidate_presentations();
                let copy_cache = uuid::Uuid::new_v4();
                self.with_file_index(|store| {
                    store.files_reset()?;
                    store.db.execute("DELETE FROM copy_sources", [])?;
                    store.db.execute(
                        "UPDATE copy_cache SET id=?1",
                        [copy_cache.as_bytes().as_slice()],
                    )?;
                    store.db.execute("DELETE FROM items", [])?;
                    Ok(())
                })?;
                self.copy_cache = copy_cache;
                self.copy_revision = self.copy_revision.wrapping_add(1);
                self.copy_projection.clear();
                self.end = None;
                self.first = None;
                self.newest = None;
                self.reaches_end = false;
                self.middle = None;
                self.forward = None;
                self.slide = None;
                self.paging = false;
                self.reading = Reading::Newest;
                self.provider_earlier = false;
                self.provider_unfetched = None;
                self.provider_floor = None;
                self.item_count = 0;
                self.window_rank = HistoryRank::default();
                self.provider_rank = HistoryRank::default();
                self.cached_earlier = false;
                self.pending_earlier = None;
                self.pending_pivot = None;
                self.room = false;
                self.fill = Fill::Idle;
                self.latest_boundary = None;
                self.opening_history_end = None;
                self.dirty = true;
                out.push(Event::Reset { reason });
                self.trim_wal();
                return Ok(out);
            }
            Event::HistoryLoading(false) => {
                // A failed provider request must not leave its cursor waiting
                // for an unrelated later history response. Successful pages
                // consume the cursor before publishing loading=false.
                self.pending_earlier = None;
                self.pending_pivot = None;
                self.latest_boundary = None;
                // Successful pages arrive first, so only a failure ends a
                // fill here.
                if self.fill == Fill::Requested {
                    self.fill = Fill::Ended;
                }
                out.push(Event::HistoryLoading(false));
                return Ok(out);
            }
            // Nobody asked for a page `fill` asked for, so its failure is
            // nobody's error. The reader can still ask, and hear why it fails.
            Event::HistoryError(error) if matches!(self.fill, Fill::Requested | Fill::Ended) => {
                tracing::debug!(%error, "No earlier history to fill the transcript window");
                self.fill = Fill::Unanswered;
                return Ok(out);
            }
            Event::HistoryError(error) => {
                self.history_failed();
                out.push(Event::HistoryError(error));
                return Ok(out);
            }
            Event::LatestHistoryStarted => {
                let latest: Option<i64> =
                    self.db
                        .query_row("SELECT MAX(ordinal) FROM items", [], |row| row.get(0))?;
                self.latest_boundary =
                    Some(latest.map_or(LatestBoundary::BeforeAll, LatestBoundary::After));
                out.push(Event::LatestHistoryStarted);
                return Ok(out);
            }
            event @ (Event::Exited { .. } | Event::Error { fatal: true, .. }) => {
                self.latest_boundary = None;
                self.pending_earlier = None;
                self.pending_pivot = None;
                out.push(event);
                return Ok(out);
            }
            event @ Event::TurnFinished { .. } => {
                // An idle chat rarely writes, so the WAL's retained megabyte
                // and the page cache would otherwise sit in memory until its
                // next turn.
                self.settle();
                out.push(event);
                return Ok(out);
            }
            other => {
                out.push(other);
                return Ok(out);
            }
        }
        self.trim_wal();
        Ok(out)
    }
    fn buffer_append(&mut self, next: PendingAppend) -> Result<Option<String>, StoreError> {
        if let Some(pending) = &mut self.pending_append
            && pending.continues_with(&next)
        {
            pending.body.push_str(&next.body);
            pending.at = next.at;
            self.dirty = true;
            return Ok(None);
        }
        self.flush_append()?;
        let warning = if next.body.len() > APPEND_BATCH_BYTES {
            self.write_append(&next)?
        } else {
            self.pending_append = Some(next);
            None
        };
        self.dirty = true;
        Ok(warning)
    }

    fn flush_append(&mut self) -> Result<(), StoreError> {
        let Some(pending) = self.pending_append.take() else {
            return Ok(());
        };
        match self.write_append(&pending) {
            Ok(warning) => {
                if warning.is_some() {
                    self.pending_append_warning = warning;
                }
                Ok(())
            }
            Err(error) => {
                self.pending_append = Some(pending);
                Err(error)
            }
        }
    }

    fn write_append(&mut self, append: &PendingAppend) -> Result<Option<String>, StoreError> {
        match append.kind {
            AppendKind::Text { role, thinking } => {
                self.append_text(&append.id, role, thinking, &append.body)
            }
            AppendKind::ToolInput { offset } => {
                self.append_tool_input(&append.id, offset, &append.body, append.at)
            }
        }
    }

    fn append_tool_input(
        &mut self,
        id: &str,
        offset: usize,
        delta: &str,
        at: Option<u64>,
    ) -> Result<Option<String>, StoreError> {
        let cached: Option<(Vec<u8>, usize)> = self
            .db
            .prepare_cached("SELECT metadata,len0 FROM items WHERE id=?1")?
            .query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let Some((metadata, length)) = cached else {
            return Ok(Some(format!(
                "Input for uncached provider item {} was not cached",
                brief(id)
            )));
        };
        let mut item: Item = postcard::from_bytes(&metadata)?;
        if !matches!(
            item.content,
            ItemContent::Tool {
                status: crate::chat::ToolStatus::Running,
                ..
            }
        ) || (offset != 0 && offset != length)
        {
            // A complete item can supersede its stream before a late
            // continuation arrives. Leave that item intact.
            return Ok(None);
        }
        item.started_at = item.started_at.or(item.at).or(at);
        item.at = at;
        let metadata = postcard::to_stdvec(&item)?;
        let transaction = self.db.transaction()?;
        if offset == 0 && length != 0 && !delta.is_empty() {
            // A restarted block with the same ID can inherit the previous
            // input from its empty opening Item. Replace it on the first bytes.
            transaction.execute("DELETE FROM chunks WHERE id=?1 AND field=0", [id])?;
        }
        insert_body(&transaction, id, 0, offset as i64, delta)?;
        let length = if delta.is_empty() {
            length
        } else {
            offset + delta.len()
        };
        transaction.execute(
            "UPDATE items SET len0=?2,metadata=?3 WHERE id=?1",
            params![id, length, metadata],
        )?;
        transaction.commit()?;
        self.changed(id);
        self.trim_wal();
        Ok(None)
    }

    fn append_text(
        &mut self,
        id: &str,
        role: Role,
        thinking: bool,
        delta: &str,
    ) -> Result<Option<String>, StoreError> {
        let mut warning = None;
        if !self.exists(id)? {
            warning = self.put_inner(
                Item {
                    id: id.into(),
                    role,
                    // A delta stream carries no phase, so the shell this
                    // synthesizes to hold the text names the default rather
                    // than inventing narration the provider never declared.
                    content: ItemContent::Text {
                        text: String::new(),
                        thinking,
                        phase: Phase::Final,
                    },
                    started_at: None,
                    at: None,
                },
                false,
            )?;
            self.copy_remove(&[id.to_owned()])?;
            if !self.exists(id)? {
                // The item could not be cached. Removing its copy source can
                // still leave a checkpoint due.
                self.trim_wal();
                return Ok(warning);
            }
        }
        let (metadata, length): (Vec<u8>, i64) =
            self.db
                .query_row("SELECT metadata,len0 FROM items WHERE id=?1", [id], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
        let mut item: Item = postcard::from_bytes(&metadata)?;
        if !matches!(item.content, ItemContent::Text { .. }) {
            return Err(format!("Provider reused non-text item ID {id} for a text delta").into());
        }
        if !delta.is_empty() {
            // A streaming item is restamped by every delta, so the stamp a
            // finished item carries is the moment its last delta arrived.
            let at = observed_at();
            item.started_at = item.started_at.or(item.at).or(at);
            item.at = at;
            let stamped = postcard::to_stdvec(&item)?;
            let transaction = self.db.transaction()?;
            insert_body(&transaction, id, 0, length, delta)?;
            transaction.execute(
                "UPDATE items SET len0=len0+?2,metadata=?3 WHERE id=?1",
                params![id, delta.len() as i64, stamped],
            )?;
            Self::copy_parent_append(&transaction, id, delta.len())?;
            transaction.commit()?;
            self.changed(id);
        }
        self.trim_wal();
        Ok(warning)
    }
    /// Slide the window toward earlier history. It keeps the older half of
    /// what is displayed, where a reader paging back is, and fills the rest
    /// from before it.
    pub fn earlier(&mut self) -> Result<PageResult, String> {
        // The reader's own request follows, and its error is theirs.
        if self.fill == Fill::Ended {
            self.fill = Fill::Unanswered;
        }
        // A page that arrived since the window was built, as one `fill` asked
        // for may have, is shown by building the window again: one with room
        // grows into it.
        if self.room
            && self.dirty
            && let Some((ordinal, _)) = self.first
            && self
                .db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM items WHERE ordinal<?1)",
                    [ordinal],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(|e| e.to_string())?
        {
            return Ok(PageResult::Cached);
        }
        if self.cached_earlier {
            if let Some(first) = self.first {
                self.slide_earlier(first, self.middle);
            }
            Ok(PageResult::Cached)
        } else if self.provider_earlier {
            // A window with room keeps everything it shows and grows into the
            // page. Only a full one slides, or the provider's page would push
            // out the newer half of a window too short to fill the screen.
            if !self.room {
                self.pending_earlier = self.first;
                self.pending_pivot = self.middle;
            }
            Ok(PageResult::AskProvider)
        } else {
            Ok(PageResult::AlreadyAtEdge)
        }
    }
    /// The reader moved away from the newest history. When what they were
    /// last shown was the newest window, the window keeps starting where it
    /// did as items arrive, rather than dropping what they are reading.
    fn hold(&mut self) {
        if self.reading == Reading::Newest {
            let from = if self.reaches_end && self.end.is_none() && self.forward.is_none() {
                self.first
            } else {
                None
            };
            self.reading = Reading::Held { from };
        }
    }
    /// Whether to ask the provider for an earlier page that nobody asked
    /// for, and if so record that it is on its way. A provider hands history
    /// over in pages of its own records, which can amount to only a few
    /// rows: a run of tool calls, or attachments and bookkeeping records the
    /// transcript does not show. The window is filled to its budget from such
    /// pages before a reader has to ask, one page at a time, and only once the
    /// last window built is current. A conversation whose window nobody reads
    /// after it changes fetches nothing more, and the actor asks only while
    /// someone has the conversation shown, so the host's own snapshots fetch
    /// nothing. One that is read fetches at most the pages that fill its
    /// budget.
    ///
    /// A request that fails, or that the provider answers without a page,
    /// is not retried until a page arrives, as one the reader asks for is
    /// not ([`Fill::Unanswered`]).
    pub(super) fn fill(&mut self) -> bool {
        if !self.wants_fill() {
            return false;
        }
        self.fill = Fill::Requested;
        true
    }
    /// Hands the page [`Store::fill`] asked for, still on its way, to a
    /// reader who asks for an earlier page: a second request would be refused
    /// as a second load. Its arrival answers the reader, and its failure is
    /// the reader's to see. Returns whether there was such a page.
    pub(super) fn adopt_fill(&mut self) -> bool {
        let requested = self.fill == Fill::Requested;
        if requested {
            self.fill = Fill::Idle;
        }
        requested
    }
    /// A history request failed without a history event saying so, as an
    /// adapter refusing it does, or ended without a page. Fills wait for a
    /// page before asking again.
    pub(super) fn history_failed(&mut self) {
        self.fill = Fill::Unanswered;
        self.pending_earlier = None;
        self.pending_pivot = None;
    }
    /// Whether [`Store::fill`] would ask for a page now.
    pub(super) fn wants_fill(&self) -> bool {
        self.room
            && self.provider_earlier
            && self.fill == Fill::Idle
            && !self.dirty
            && self.pending_earlier.is_none()
    }
    /// End the next window at `pivot`, or at `first` when the window has no
    /// distinct middle, so that it starts before `first`.
    fn slide_earlier(&mut self, first: Cursor, pivot: Option<Cursor>) {
        let pivot = pivot.filter(|pivot| *pivot > first).unwrap_or(first);
        self.end = Some((pivot.0, pivot.1 + 1));
        self.forward = None;
        self.slide = Some(Slide::Earlier { from: first });
        self.paging = true;
        self.dirty = true;
    }
    /// Slide the window toward newer history. It keeps the newer half of
    /// what is displayed and continues after it. Only a few cursors are
    /// retained, regardless of conversation length.
    pub fn later(&mut self) -> Result<PageResult, String> {
        let Some(newest) = self.newest.filter(|_| self.end.is_some()) else {
            return Ok(PageResult::AlreadyAtEdge);
        };
        let pivot = self
            .middle
            .filter(|pivot| *pivot < newest)
            .unwrap_or(newest);
        self.forward = Some(pivot);
        self.slide = Some(Slide::Later { from: newest });
        self.paging = true;
        self.pending_earlier = None;
        self.pending_pivot = None;
        self.dirty = true;
        Ok(PageResult::Cached)
    }
    /// Present the window around the item at `index` of the cached
    /// conversation, for a reader who moved straight there. Up to a quarter
    /// of a window's rows and bytes go before it, and never so many that its
    /// own first row is left out, so the item is in the window even when it
    /// or the items around it are large, with room both ways to
    /// read on before the next page. Where the window shown reaches the
    /// conversation's end and holds the item, that window stays as it is, and
    /// where the latest window holds it, this is the latest window. Either way
    /// the reader is somewhere other than the conversation's end, so the
    /// window stays with them as it grows
    /// ([`Reading::Held`]); the newest window shown is kept as it was.
    pub fn seek(&mut self, index: u64) -> Result<PageResult, String> {
        self.flush_append()?;
        let total = self.item_count;
        if total == 0 {
            return Err("No cached transcript is available".into());
        }
        // The window shown reaches the conversation's end, and the item is in
        // it, or arrived after it: the reader moved within that window, which
        // stays as it is. Rebuilt around the item, a window would start a
        // quarter of a window before it, and when the item is a message too
        // long for one window, it would end inside that message, short of the
        // end the reader was just reading.
        if self.reaches_end
            && self.end.is_none()
            && self.forward.is_none()
            && !self.paging
            && let Some((ordinal, _)) = self.first
            && index
                >= self
                    .window_rank
                    .before(&self.db, ordinal)
                    .map_err(|e| e.to_string())?
        {
            self.hold();
            return Ok(PageResult::Cached);
        }
        // The latest window holds the newest items whose rows fit it whole.
        let latest = self.fitting(
            &format!("SELECT {CHARGE} FROM items ORDER BY ordinal DESC LIMIT ?2"),
            params![PART_BYTES as i64, WINDOW_ITEMS as i64],
            WINDOW_ITEMS,
            WINDOW_BYTES,
        )?;
        if index >= total.saturating_sub(latest.0) {
            if self.end.is_some() || self.forward.is_some() || self.paging {
                self.latest();
                self.reading = Reading::Held { from: None };
            } else {
                self.hold();
            }
            return Ok(PageResult::Cached);
        }
        // The item, and what the window charges for its first row: its
        // metadata, the first part of its text or its excerpts, and its
        // attachment when the row has room for it.
        let sought: Option<(i64, i64, i64, i64)> = self
            .db
            .query_row(
                "SELECT ordinal, length(metadata), MIN(len0 + len1, ?2), len2
                 FROM items ORDER BY ordinal LIMIT 1 OFFSET ?1",
                params![index as i64, PART_BYTES as i64],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some((ordinal, metadata, shown, attachment)) = sought else {
            return Ok(PageResult::AlreadyAtEdge);
        };
        let row = [metadata, shown, 128]
            .into_iter()
            .map(|bytes| usize::try_from(bytes).unwrap_or(usize::MAX))
            .fold(0, usize::saturating_add);
        let attachment = usize::try_from(attachment).unwrap_or(usize::MAX);
        let row = match row.saturating_add(attachment) {
            attached if attached <= WINDOW_BYTES => attached,
            _ => row,
        };
        // The items just before it, newest first, as many as fit a quarter
        // of the window and leave room for it.
        let before = self.fitting(
            &format!(
                "SELECT {CHARGE}, ordinal FROM items WHERE ordinal < ?3
                 ORDER BY ordinal DESC LIMIT ?2"
            ),
            params![PART_BYTES as i64, WINDOW_ITEMS as i64 / 4, ordinal],
            WINDOW_ITEMS / 4,
            (WINDOW_BYTES / 4).min(WINDOW_BYTES.saturating_sub(row)),
        )?;
        self.forward = Some((before.1.unwrap_or(ordinal), 0));
        self.end = None;
        self.slide = None;
        self.paging = false;
        self.reading = Reading::Held { from: None };
        self.pending_earlier = None;
        self.pending_pivot = None;
        self.dirty = true;
        Ok(PageResult::Cached)
    }
    /// How many of the items `query` lists fit whole in `rows` rows and
    /// `bytes` bytes, as a window charges them, and the ordinal of the last
    /// that fits when the query lists ordinals second.
    fn fitting(
        &self,
        query: &str,
        params: impl rusqlite::Params,
        rows: usize,
        bytes: usize,
    ) -> Result<(u64, Option<i64>), String> {
        let mut statement = self.db.prepare(query).map_err(|e| e.to_string())?;
        let mut listed = statement.query(params).map_err(|e| e.to_string())?;
        let (mut count, mut last, mut used_rows, mut used_bytes) = (0, None, 0usize, 0usize);
        while let Some(row) = listed.next().map_err(|e| e.to_string())? {
            let charge = usize::try_from(row.get::<_, i64>(0).map_err(|e| e.to_string())?)
                .unwrap_or(usize::MAX);
            let parts = usize::try_from(row.get::<_, i64>(1).map_err(|e| e.to_string())?)
                .unwrap_or(usize::MAX);
            used_rows = used_rows.saturating_add(parts);
            used_bytes = used_bytes.saturating_add(charge);
            if used_rows > rows || used_bytes > bytes {
                break;
            }
            count += 1;
            last = row.get::<_, i64>(2).ok();
        }
        Ok((count, last))
    }
    /// Follow the conversation's newest history again, as a reader at its
    /// end does.
    pub fn latest(&mut self) {
        self.reaches_end = false;
        self.reading = Reading::Newest;
        self.paging = false;
        self.forward = None;
        self.end = None;
        self.slide = None;
        self.pending_earlier = None;
        self.pending_pivot = None;
        self.dirty = true;
    }
    fn field(&self, id: &str, field: i64, start: usize, end: usize) -> Result<Vec<u8>, StoreError> {
        read_field(&self.db, id, field, start, end)
    }
    /// Where the character at or before `target` in one field starts.
    fn boundary(&self, id: &str, field: i64, target: usize) -> Result<usize, StoreError> {
        if target == 0 {
            return Ok(0);
        }
        let start = target.saturating_sub(3);
        let bytes = self.field(id, field, start, target + 1)?;
        Ok(bytes
            .iter()
            .rposition(|byte| byte & 0xc0 != 0x80)
            .map_or(target, |index| start + index)
            .min(target))
    }
    /// Where a field is cut near `target`: after the last line that ends
    /// within `LINE_BYTES` before it, so that what follows starts where a
    /// line does and the first byte it shows is the one that says what the
    /// line is. A longer line is cut as any other text is.
    fn line_boundary(&self, id: &str, field: i64, target: usize) -> Result<usize, StoreError> {
        let start = target.saturating_sub(LINE_BYTES);
        match self
            .field(id, field, start, target)?
            .iter()
            .rposition(|byte| *byte == b'\n')
        {
            Some(index) => Ok(start + index + 1),
            None => self.boundary(id, field, target),
        }
    }
    /// Where the first line that starts within `LINE_BYTES` after `target`
    /// begins, or the character at `target` when none does.
    fn next_line(&self, id: &str, field: i64, target: usize) -> Result<usize, StoreError> {
        match self
            .field(id, field, target, target + LINE_BYTES)?
            .iter()
            .position(|byte| *byte == b'\n')
        {
            Some(index) => Ok(target + index + 1),
            None => self.boundary(id, field, target),
        }
    }
    /// A step's input or output as one transcript row shows it: whole when it
    /// is at most `EXCERPT_BYTES`, and otherwise its first and last lines with
    /// a line between them saying how much was left out. Copy still reads the
    /// whole field through the item's copy source.
    fn excerpt(&self, id: &str, field: i64, length: usize) -> Result<String, StoreError> {
        let text = |start, end| -> Result<String, StoreError> {
            String::from_utf8(self.field(id, field, start, end)?)
                .map_err(|error| StoreError::Invalid(error.to_string()))
        };
        if length <= EXCERPT_BYTES {
            return text(0, length);
        }
        let head = self.line_boundary(id, field, EXCERPT_HEAD_BYTES)?;
        let tail = self.next_line(id, field, length - EXCERPT_TAIL_BYTES)?;
        let mut excerpt = text(0, head)?;
        if !excerpt.ends_with('\n') {
            excerpt.push('\n');
        }
        excerpt.push_str(&crate::chat::excerpt_gap((tail - head) as u64));
        excerpt.push_str(&text(tail, length)?);
        Ok(excerpt)
    }
    /// Marks every cached step still running or waiting as stopped, once the provider
    /// that ran it has exited and nothing will report its end. A step's
    /// status is part of its metadata, so its cached output is kept as is.
    pub(super) fn stop_running_steps(&mut self) -> Result<(), String> {
        self.flush_append()?;
        let mut statement = self
            .db
            .prepare("SELECT id,metadata FROM items")
            .map_err(|e| e.to_string())?;
        let mut stopped = Vec::new();
        let mut rows = statement.query([]).map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let metadata: Vec<u8> = row.get(1).map_err(|e| e.to_string())?;
            let mut item: Item = postcard::from_bytes(&metadata).map_err(|e| e.to_string())?;
            if let Some(status) = item.content.status_mut()
                && status.is_live()
            {
                *status = crate::chat::ToolStatus::Stopped;
                // It ended now, so its duration runs to the provider's exit.
                item.started_at = item.started_at.or(item.at);
                item.at = observed_at();
                let id: String = row.get(0).map_err(|e| e.to_string())?;
                stopped.push((id, postcard::to_stdvec(&item).map_err(|e| e.to_string())?));
            }
        }
        drop(rows);
        drop(statement);
        let transaction = self.db.transaction().map_err(|e| e.to_string())?;
        for (id, metadata) in &stopped {
            transaction
                .execute(
                    "UPDATE items SET metadata=?2 WHERE id=?1",
                    params![id, metadata],
                )
                .map_err(|e| e.to_string())?;
        }
        // Delegated edits can be the only live rows left, even when the main
        // transcript has no steps to stop. Keep both projections atomic.
        let revision = self.file_revision.saturating_add(1);
        let files_stopped =
            file_changes::stop_running_edits(&transaction, revision).map_err(|e| e.to_string())?;
        if files_stopped {
            transaction
                .execute("UPDATE file_metadata SET revision=?1", [revision])
                .map_err(|e| e.to_string())?;
        }
        transaction.commit().map_err(|e| e.to_string())?;
        if files_stopped {
            self.file_revision = revision;
        }
        for (id, _) in &stopped {
            self.changed(id);
        }
        self.dirty |= !stopped.is_empty() || files_stopped;
        Ok(())
    }
    fn changed(&mut self, id: &str) {
        self.following.changed(id);
        if let Some(changed) = &mut self.changed {
            changed.insert(id.into());
            if changed.len() > WINDOW_ITEMS * 2 {
                self.changed = None;
            }
        }
    }
    #[cfg(test)]
    pub(super) fn window(&mut self) -> Result<Window, String> {
        self.window_reusing(&mut Vec::new())
    }
    #[cfg(test)]
    pub(crate) fn items_for_test(&mut self) -> Vec<Arc<Item>> {
        self.window().unwrap().items
    }
    pub(super) fn window_reusing(
        &mut self,
        previous: &mut Vec<std::sync::Arc<Item>>,
    ) -> Result<Window, String> {
        self.flush_append()?;
        let mut copy_projection = Vec::new();
        // The provider can choose the same ID as a generated part. The
        // database record and part index name the resident allocation.
        let old: std::collections::HashMap<_, _> = self
            .presented_cursors
            .iter()
            .copied()
            .zip(previous.iter().zip(&self.copy_projection))
            .collect();
        let mut reused = std::collections::HashSet::new();
        let records = {
            let query = if self.forward.is_some() {
                "SELECT id,ordinal,metadata,len0,len1,len2,spans FROM items WHERE ordinal>=?1 ORDER BY ordinal ASC LIMIT 129"
            } else {
                "SELECT id,ordinal,metadata,len0,len1,len2,spans FROM items WHERE ordinal<=?1 ORDER BY ordinal DESC LIMIT 129"
            };
            let mut statement = self.db.prepare(query).map_err(|e| e.to_string())?;
            let rows = statement
                .query_map(
                    [self
                        .forward
                        .or(self.end)
                        .map_or(i64::MAX, |cursor| cursor.0)],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, Vec<u8>>(2)?,
                            row.get::<_, i64>(3)? as usize,
                            row.get::<_, i64>(4)? as usize,
                            row.get::<_, i64>(5)? as usize,
                            row.get::<_, Vec<u8>>(6)?,
                        ))
                    },
                )
                .map_err(|e| e.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?
        };
        let mut items = Vec::new();
        let mut cursors = Vec::new();
        let mut bytes = 0;
        let mut first = None;
        let mut newest = None;
        // How many parts the newest item has, which says whether the window
        // ends inside it.
        let mut newest_parts = 0;
        // Whether the budget, rather than the cached history, ended the window.
        let mut full = false;
        'records: for (id, ordinal, metadata, len0, len1, len2, spans) in records {
            let base: Item = postcard::from_bytes(&metadata).map_err(|e| e.to_string())?;
            let spans: Vec<usize> = postcard::from_bytes(&spans).map_err(|e| e.to_string())?;
            let patch = matches!(base.content, ItemContent::Changes { .. });
            let cut = |target: usize| {
                if patch {
                    self.line_boundary(&id, 0, target)
                } else {
                    self.boundary(&id, 0, target)
                }
            };
            // A step is one row whatever it printed; a long input or output
            // is shown as an excerpt. Everything else pages its one body.
            let excerpted = matches!(
                base.content,
                ItemContent::Command { .. } | ItemContent::Tool { .. }
            );
            let total = if excerpted { len0 + len1 } else { len0 };
            let kind = layout(&base.content);
            let parts = if excerpted {
                1
            } else {
                total.max(1).div_ceil(PART_BYTES)
            };
            let until =
                if self.forward.is_none() && self.end.is_some_and(|cursor| cursor.0 == ordinal) {
                    self.end.unwrap().1.min(parts)
                } else {
                    parts
                };
            let from = self
                .forward
                .filter(|cursor| cursor.0 == ordinal)
                .map_or(0, |cursor| cursor.1.min(parts));
            for index in 0..until.saturating_sub(from) {
                let part = if self.forward.is_some() {
                    from + index
                } else {
                    until - index - 1
                };
                let (start, end) = if excerpted {
                    (0, total)
                } else {
                    let start = cut(part * PART_BYTES)?;
                    let end = if (part + 1) * PART_BYTES >= total {
                        total
                    } else {
                        cut((part + 1) * PART_BYTES)?
                    };
                    (start, end)
                };
                let (start0, end0) = (start.min(len0), end.min(len0));
                let (start1, end1) = (start.saturating_sub(len0), end.saturating_sub(len0));
                // What the row carries of its bodies, which is all of them
                // unless an excerpt stands in for one.
                let shown = if excerpted {
                    excerpt_bytes(len0) + excerpt_bytes(len1)
                } else {
                    end - start
                };
                // A part's identity carries its field ranges and layout so
                // disclosure state cannot move to different bytes on rewrite.
                let item_id = if part > 0 {
                    std::borrow::Cow::Owned(
                        crate::chat::TranscriptPart {
                            item: &id,
                            index: part,
                            layout: kind,
                            fields: [(start0, end0), (start1, end1)],
                        }
                        .id(),
                    )
                } else {
                    std::borrow::Cow::Borrowed(base.id.as_str())
                };
                let attached = if len2 > 0 && metadata.len() + shown + len2 + 128 <= WINDOW_BYTES {
                    len2
                } else {
                    0
                };
                let size = metadata.len() + shown + 128 + attached;
                if !items.is_empty() && (bytes + size > WINDOW_BYTES || items.len() == WINDOW_ITEMS)
                {
                    full = true;
                    break 'records;
                }
                let copy_source = if text_copy::copy_field(&base).is_some() {
                    self.copy_parent_source(&id)?
                } else {
                    None
                };
                if self
                    .changed
                    .as_ref()
                    .is_some_and(|changed| !changed.contains(&id))
                    && let Some((previous, source)) = old.get(&(ordinal, part))
                    && previous.id == item_id
                    && *source == &copy_source
                {
                    reused.insert((ordinal, part));
                    newest = Some(
                        newest.map_or((ordinal, part), |old: Cursor| old.max((ordinal, part))),
                    );
                    if newest == Some((ordinal, part)) {
                        newest_parts = parts;
                    }
                    first =
                        Some(first.map_or((ordinal, part), |old: Cursor| old.min((ordinal, part))));
                    bytes += size;
                    copy_projection.push(copy_source);
                    cursors.push((ordinal, part));
                    items.push(std::sync::Arc::clone(previous));
                    continue;
                }
                let mut item = base.clone();
                if part > 0 {
                    item.id = item_id.into_owned();
                }
                let (body0, body1) = if excerpted {
                    (self.excerpt(&id, 0, len0)?, self.excerpt(&id, 1, len1)?)
                } else {
                    (
                        String::from_utf8(self.field(&id, 0, start0, end0)?)
                            .map_err(|e| e.to_string())?,
                        String::new(),
                    )
                };
                // An inline attachment is never paged: half a base64 payload renders as
                // nothing, so it is restored whole or replaced by an explanation.
                let attachment = if len2 > 0 && metadata.len() + shown + len2 + 128 <= WINDOW_BYTES
                {
                    Some(
                        String::from_utf8(self.field(&id, 2, 0, len2)?)
                            .map_err(|e| e.to_string())?,
                    )
                } else {
                    None
                };
                let attached = attachment.as_ref().map_or(0, String::len);
                match &mut item.content {
                    ItemContent::Text { text, .. } => *text = body0,
                    ItemContent::Delivery { body, .. } => *body = body0,
                    ItemContent::Command { output, .. } => *output = body0,
                    // Each file is given the lines of its patch that fall in
                    // this part, and a part names only the files it has lines
                    // of. A path is what the view counts edited files by, so
                    // unlike a command's label it does not say which part
                    // this is.
                    ItemContent::Changes { changes, .. } => {
                        let mut lengths = spans.iter();
                        let mut from = 0;
                        changes.retain_mut(|change| {
                            let length = lengths.next().copied().unwrap_or(0);
                            let (begin, end) = (from, from + length);
                            from = end;
                            // A file without a patch goes with the part its
                            // place falls in, which at the very end is the
                            // last.
                            let within = if length == 0 {
                                (start0..end0).contains(&begin) || (begin == len0 && end0 == len0)
                            } else {
                                begin < end0 && end > start0
                            };
                            if within {
                                change.diff = body0
                                    [begin.max(start0) - start0..end.min(end0) - start0]
                                    .into();
                            }
                            within
                        });
                    }
                    // Bounded when the item was cached, so there is no chunked
                    // body to restore here.
                    ItemContent::WebSearch { .. } => {}
                    ItemContent::Tool { input, output, .. } => {
                        *input = body0;
                        *output = body1;
                    }
                    ItemContent::Image {
                        path, description, ..
                    } => {
                        *description = body0;
                        match attachment {
                            Some(data) => *path = data,
                            None if len2 > 0 => {
                                *description = format!(
                                    "{description} (inline image of {} KiB exceeds the presentation window)",
                                    len2 / 1024
                                );
                            }
                            None => {}
                        }
                    }
                }
                let size = metadata.len() + shown + 128 + attached;
                if !items.is_empty() && (bytes + size > WINDOW_BYTES || items.len() == WINDOW_ITEMS)
                {
                    full = true;
                    break 'records;
                }
                if size > WINDOW_BYTES {
                    return Err(
                        "Provider item metadata exceeds native presentation capacity".into(),
                    );
                }
                newest =
                    Some(newest.map_or((ordinal, part), |old: Cursor| old.max((ordinal, part))));
                if newest == Some((ordinal, part)) {
                    newest_parts = parts;
                }
                bytes += size;
                first = Some(first.map_or((ordinal, part), |old: Cursor| old.min((ordinal, part))));
                copy_projection.push(copy_source);
                cursors.push((ordinal, part));
                items.push(std::sync::Arc::new(item));
            }
        }
        // A nearly window-sized image may leave room only for the overlap.
        // Retry without that chunk so pagination always advances. No residents
        // have been consumed yet, and the retry skips this boundary exactly once.
        if self.paging && items.len() == 1 {
            if let Some(cursor) = self.forward
                && newest == self.newest
                && newest == Some(cursor)
            {
                self.forward = Some((cursor.0, cursor.1 + 1));
                return self.window_reusing(previous);
            }
            if self.forward.is_none()
                && let Some(cursor) = self.first
                && first == Some(cursor)
                && self.end == Some((cursor.0, cursor.1 + 1))
            {
                self.end = Some(cursor);
                return self.window_reusing(previous);
            }
        }
        // A slide keeps half of what was displayed. When the history past
        // its pivot is too large to fit beside that half, the window holds
        // nothing new; page from the old edge instead, as a page without
        // that overlap would.
        if self.paging {
            match self.slide {
                Some(Slide::Earlier { from })
                    if self.forward.is_none()
                        && first.is_some_and(|first| first >= from)
                        && self.end != Some((from.0, from.1 + 1)) =>
                {
                    self.end = Some((from.0, from.1 + 1));
                    return self.window_reusing(previous);
                }
                Some(Slide::Later { from })
                    if self.forward.is_some()
                        && newest.is_some_and(|newest| newest <= from)
                        && self.forward != Some(from) =>
                {
                    self.forward = Some(from);
                    return self.window_reusing(previous);
                }
                _ => {}
            }
        }
        // A held window read back from the end would have dropped what the
        // reader was shown; it is read on from where that started instead.
        if let Reading::Held { from: Some(from) } = self.reading
            && self.forward.is_none()
            && self.end.is_none()
            && first.is_some_and(|first| first > from)
        {
            self.forward = Some(from);
            return self.window_reusing(previous);
        }
        // A deleted tail can leave a forward window beyond every remaining
        // row. Recover the newest page before publishing an empty transcript.
        if items.is_empty() && self.forward.is_some() && self.item_count != 0 {
            self.latest();
            return self.window_reusing(previous);
        }
        if self.forward.is_none() {
            items.reverse();
            copy_projection.reverse();
            cursors.reverse();
        }
        // The UI measures the kept halves around the item at the same index
        // of the window (`scroll::Pivot`), so the two must agree.
        self.middle = cursors.get(cursors.len() / 2).copied();
        self.room = !full && items.len() < WINDOW_ITEMS && self.forward.is_none();
        self.cached_earlier = match first {
            Some((ordinal, part)) => {
                part > 0
                    || self
                        .db
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM items WHERE ordinal<?1)",
                            [ordinal],
                            |row| row.get::<_, bool>(0),
                        )
                        .map_err(|e| e.to_string())?
            }
            None => false,
        };
        self.first = first;
        self.newest = newest;
        if self.forward.is_some() {
            self.end = newest.map(|(ordinal, part)| (ordinal, part + 1));
        }
        let has_later = if self.end.is_none() {
            false
        } else if let Some((ordinal, part)) = newest {
            part + 1 < newest_parts
                || self
                    .db
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM items WHERE ordinal>?1)",
                        [ordinal],
                        |row| row.get::<_, bool>(0),
                    )
                    .map_err(|e| e.to_string())?
        } else {
            self.db
                .query_row("SELECT EXISTS(SELECT 1 FROM items)", [], |row| {
                    row.get::<_, bool>(0)
                })
                .map_err(|e| e.to_string())?
        };
        // The next live update may now use the regular trailing window. The
        // just-published forward page stays intact until data actually changes.
        self.reaches_end = !has_later;
        if !has_later {
            // Where a held window that reaches the newest history starts is
            // where it goes on starting.
            if let Reading::Held { from } = &mut self.reading {
                *from = first;
            }
            self.forward = None;
            self.end = None;
        }
        let count_before = |rank: &mut HistoryRank, ordinal: i64| {
            rank.before(&self.db, ordinal).map_err(|e| e.to_string())
        };
        let before = match first {
            Some((ordinal, _)) => count_before(&mut self.window_rank, ordinal)?,
            None => 0,
        };
        let history = crate::chat::HistoryExtent {
            before,
            after: if has_later && newest.is_some() {
                let shown = cursors.chunk_by(|left, right| left.0 == right.0).count() as u64;
                self.item_count - before - shown
            } else {
                0
            },
            unfetched: match self.provider_unfetched {
                _ if !self.provider_earlier => Some(0),
                None => None,
                // What earlier runs cached before the provider's latest page
                // is already counted before the window.
                Some(unfetched) => Some(unfetched.saturating_sub(match self.provider_floor {
                    Some(floor) => count_before(&mut self.provider_rank, floor)?,
                    None => 0,
                })),
            },
        };
        let changes = items
            .iter()
            .zip(&cursors)
            .filter(|(_, cursor)| !reused.contains(cursor))
            .map(|(item, cursor)| {
                let previous = old
                    .get(cursor)
                    .map(|(item, _)| item.as_ref())
                    .filter(|previous| previous.id == item.id);
                crate::chat::presentation::ItemChange::between(previous, item)
            })
            .collect();
        drop(old);
        self.copy_projection = copy_projection;
        self.presented_cursors = cursors;
        previous.clear();
        self.dirty = false;
        self.paging = false;
        self.slide = None;
        self.changed = Some(Default::default());
        Ok(Window {
            items,
            changes,
            has_earlier: self.cached_earlier || self.provider_earlier,
            has_later,
            history,
        })
    }
}
/// Bounds the identity fields a provider can make arbitrarily large so an
/// oversized item is shortened rather than lost. What lives in a vector
/// shares one budget and the vector is cut where that budget runs out: a
/// change set keeps its first files, each with its whole patch, and a search
/// its first results.
fn shrink(content: &mut ItemContent) {
    match content {
        ItemContent::Command {
            label,
            command,
            working_directory,
            ..
        } => {
            clamp(label, NAME_BYTES);
            clamp(command, NAME_BYTES);
            clamp(working_directory, NAME_BYTES);
        }
        // The patches are already chunks, so the paths are all there is to
        // bound. The files kept are the first ones, in order: `put_at` cuts
        // the patches to match by count.
        ItemContent::Changes { changes, .. } => {
            let mut budget = BULK_BYTES;
            let mut kept = 0;
            for change in changes.iter_mut() {
                clamp(&mut change.path, NAME_BYTES);
                let mut spent = change.path.len() + ELEMENT_BYTES;
                if let crate::chat::ChangeKind::Renamed { from } = &mut change.kind {
                    clamp(from, NAME_BYTES);
                    spent += from.len();
                }
                match budget.checked_sub(spent) {
                    Some(room) => {
                        budget = room;
                        kept += 1;
                    }
                    None => break,
                }
            }
            changes.truncate(kept);
        }
        ItemContent::WebSearch { query, results } => {
            clamp(query, NAME_BYTES);
            let mut budget = BULK_BYTES;
            results.retain_mut(|result| {
                clamp(&mut result.title, NAME_BYTES);
                clamp(&mut result.url, NAME_BYTES);
                let spent = result.title.len() + result.url.len() + ELEMENT_BYTES;
                let Some(room) = budget.checked_sub(spent) else {
                    return false;
                };
                clamp(&mut result.snippet, room);
                budget = room - result.snippet.len();
                true
            });
        }
        ItemContent::Tool { name, .. } => clamp(name, NAME_BYTES),
        ItemContent::Delivery {
            from,
            sender,
            summary,
            ..
        } => {
            clamp(from, NAME_BYTES);
            clamp(sender, NAME_BYTES);
            clamp(summary, NAME_BYTES);
        }
        // Prose and attachments keep nothing but their role and ID here; their
        // text was already taken out into chunks.
        ItemContent::Text { .. } | ItemContent::Image { .. } => {}
    }
}
/// Truncates to at most `limit` bytes without splitting a UTF-8 sequence.
fn clamp(text: &mut String, limit: usize) {
    if text.len() <= limit {
        return;
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
}
/// A caching shortfall degrades presentation; it never terminates the provider.
fn nonfatal(message: String) -> Event {
    Event::Error {
        message,
        fatal: false,
    }
}
/// Provider IDs are untrusted and unbounded; diagnostics quote only a prefix.
fn brief(id: &str) -> &str {
    let mut end = id.len().min(64);
    while end > 0 && !id.is_char_boundary(end) {
        end -= 1;
    }
    &id[..end]
}
/// The most an excerpted field's presentation carries, charged against the
/// window before it is read.
fn excerpt_bytes(length: usize) -> usize {
    if length <= EXCERPT_BYTES {
        length
    } else {
        EXCERPT_HEAD_BYTES + EXCERPT_TAIL_BYTES + EXCERPT_GAP_BYTES
    }
}
/// Names how a variant's payload is spread across the chunk fields, for the
/// part IDs of a paged item. Which field a byte offset belongs to is decided by
/// the variant, so a rewritten item can hold entirely different bytes at the
/// same offset of the same field: a tool call keeps its input in field 0 and a
/// command keeps its output there.
fn layout(content: &ItemContent) -> &'static str {
    match content {
        ItemContent::Text { .. } => "text",
        ItemContent::Command { .. } => "command",
        ItemContent::Changes { .. } => "changes",
        ItemContent::WebSearch { .. } => "search",
        ItemContent::Tool { .. } => "tool",
        ItemContent::Image { .. } => "image",
        ItemContent::Delivery { .. } => "delivery",
    }
}
fn insert_body(
    transaction: &Connection,
    id: &str,
    field: i64,
    offset: i64,
    body: &str,
) -> Result<(), StoreError> {
    let mut statement = transaction.prepare_cached("INSERT INTO chunks VALUES(?1,?2,?3,?4)")?;
    let mut start = 0;
    while start < body.len() {
        let mut end = (start + PART_BYTES).min(body.len());
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        statement.execute(params![
            id,
            field,
            offset + start as i64,
            &body.as_bytes()[start..end]
        ])?;
        start = end;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opening_item(id: &str, text: &str) -> Item {
        Item {
            role: Role::User,
            ..history_item(id, text)
        }
    }

    #[test]
    fn a_delivery_rewritten_live_keeps_its_place_and_when_it_arrived() {
        let report = |body: &str, at| Item {
            id: "turn/subagent-completed-child-turn".into(),
            role: Role::User,
            content: ItemContent::Delivery {
                kind: crate::chat::DeliveryKind::Report,
                from: String::new(),
                sender: "child".into(),
                summary: String::new(),
                body: body.into(),
            },
            started_at: None,
            at,
        };
        let mut store = Store::new().unwrap();
        store
            .apply(Event::LatestHistory {
                items: vec![
                    history_item("before", "Started the review"),
                    report("", Some(1_000)),
                    history_item("after", "Read the report"),
                ],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        store
            .apply(Event::Item(report("Fixed the leak.", None)))
            .unwrap();
        let window = store.window().unwrap();
        let ids: Vec<_> = window.items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(
            ids,
            ["before", "turn/subagent-completed-child-turn", "after"]
        );
        let filled = &window.items[1];
        assert_eq!(filled.at, Some(1_000));
        assert!(
            matches!(&filled.content, ItemContent::Delivery { body, .. } if body == "Fixed the leak.")
        );
    }

    #[test]
    fn partial_history_does_not_turn_a_live_prompt_into_the_opening() {
        use crate::chat::OpeningTitle;

        let mut store = Store::new().unwrap();
        assert_eq!(
            store
                .apply(Event::LatestHistory {
                    items: vec![opening_item("recent", "Check the sidebar layout")],
                    has_earlier: true,
                    unfetched: None,
                })
                .unwrap(),
            [Event::HistoryRecovered]
        );
        assert!(
            store
                .apply(Event::Item(opening_item("live", "Now run the tests")))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .apply(Event::History {
                    items: vec![history_item("old", "Earlier assistant message")],
                    has_earlier: false,
                    unfetched: None,
                })
                .unwrap(),
            [
                Event::OpeningTitle(OpeningTitle::Prompt("Check the sidebar layout".into())),
                Event::HistoryRecovered
            ]
        );
        assert!(
            store
                .apply(Event::Item(opening_item("next", "Commit the changes")))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_corrupt_courier_candidate_does_not_block_its_batch() {
        let mut store = Store::new().unwrap();
        for id in ["bad-metadata", "bad-length", "missing-text", "healthy"] {
            store
                .put(opening_item(id, "Release approved."), false)
                .unwrap();
        }
        store
            .db
            .execute(
                "UPDATE items SET metadata=x'FF' WHERE id='bad-metadata'",
                [],
            )
            .unwrap();
        store
            .db
            .execute(
                "UPDATE items SET len0=?1 WHERE id='bad-length'",
                [super::super::FRAME_LIMIT + 1],
            )
            .unwrap();
        store
            .db
            .execute("DELETE FROM chunks WHERE id='missing-text'", [])
            .unwrap();
        let pending = [
            "bad-metadata",
            "bad-length",
            "missing-text",
            "healthy",
            "missing",
        ]
        .map(String::from)
        .into_iter()
        .collect();
        let mut checked = Vec::new();
        let items = store
            .reader()
            .receipt_candidates(&pending, &mut checked)
            .unwrap();
        assert_eq!(checked.into_iter().collect::<HashSet<_>>(), pending);
        let [healthy] = items.as_slice() else {
            panic!("expected only the healthy candidate, got {items:?}");
        };
        assert_eq!(healthy.id, "healthy");
        assert_eq!(
            healthy.content,
            opening_item("healthy", "Release approved.").content,
        );
    }

    #[test]
    fn live_opening_requires_coverage_for_the_current_session() {
        use crate::chat::OpeningTitle;

        let session = |id: &str| Event::Session {
            id: id.into(),
            title: None,
        };
        let mut store = Store::new().unwrap();
        assert!(
            store
                .apply(Event::OpeningHistoryComplete)
                .unwrap()
                .is_empty()
        );
        store.apply(session("new")).unwrap();
        assert_eq!(
            store
                .apply(Event::Item(opening_item("first", "Design the sidebar")))
                .unwrap(),
            [Event::OpeningTitle(OpeningTitle::Prompt(
                "Design the sidebar".into()
            ))]
        );
        store.apply(session("resumed")).unwrap();
        assert!(
            store
                .apply(Event::Item(opening_item("unknown", "Now run the tests")))
                .unwrap()
                .is_empty()
        );
        store
            .apply(Event::LatestHistory {
                items: vec![],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        assert_eq!(
            store
                .apply(Event::Item(opening_item("known", "Review the design")))
                .unwrap(),
            [Event::OpeningTitle(OpeningTitle::Prompt(
                "Review the design".into()
            ))]
        );
        store
            .apply(Event::Reset {
                reason: "New conversation".into(),
            })
            .unwrap();
        assert!(
            store
                .apply(Event::Item(opening_item("after-reset", "Run the checks")))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn startup_cache_write_failure_retries_the_same_event_after_repair() {
        let mut store = Store::new().unwrap();
        let event = Event::History {
            items: vec![history_item("saved", "The exact saved body")],
            has_earlier: false,
            unfetched: None,
        };
        store.read_only_for_test().unwrap();
        assert!(matches!(
            store.apply_for_start(event.clone()),
            Err(crate::chat::protocol::SetupError::Unavailable(_))
        ));
        store.db.pragma_update(None, "query_only", false).unwrap();
        store.apply_for_start(event).unwrap();
        assert_eq!(store.window().unwrap().items[0].id, "saved");
        assert_copy(&store, "saved", "The exact saved body");
    }

    #[test]
    fn startup_invalid_delta_and_sqlite_constraint_are_not_resource_failures() {
        let mut store = Store::new().unwrap();
        store
            .apply(Event::Item(history_item("text", "saved")))
            .unwrap();
        store
            .apply(Event::Item(Item {
                id: "tool".into(),
                role: Role::Assistant,
                started_at: None,
                at: None,
                content: ItemContent::Tool {
                    name: "exec".into(),
                    input: String::new(),
                    output: String::new(),
                    status: crate::chat::ToolStatus::Running,
                },
            }))
            .unwrap();
        for (id, offset) in [("text", 0), ("tool", 1)] {
            assert!(matches!(
                store.apply_for_start(Event::OutputDelta {
                    id: id.into(),
                    offset,
                    delta: "invalid continuation".into(),
                }),
                Err(crate::chat::protocol::SetupError::Invalid(_))
            ));
        }
        store
            .db
            .execute_batch(
                "CREATE TRIGGER refuse_item BEFORE INSERT ON items BEGIN
                 SELECT RAISE(ABORT, 'fixture constraint'); END;",
            )
            .unwrap();
        assert!(matches!(
            store.apply_for_start(Event::Item(history_item("rejected", "body"))),
            Err(crate::chat::protocol::SetupError::Invalid(_))
        ));
    }

    use crate::chat::Role;
    use std::os::unix::fs::PermissionsExt;

    fn wal_bytes(store: &Store) -> u64 {
        match fs::metadata(store.directory().join("transcript.sqlite-wal")) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => panic!("WAL observation failed: {error}"),
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    #[ignore = "I/O measurement; run individually with a disk-backed /var/tmp"]
    fn measure_disk_writes_per_streamed_turn() {
        fn io_bytes() -> (u64, u64) {
            let contents = fs::read_to_string("/proc/thread-self/io").unwrap();
            let value = |key| {
                contents
                    .lines()
                    .find_map(|line| line.strip_prefix(key))
                    .unwrap()
                    .trim()
                    .parse::<u64>()
                    .unwrap()
            };
            (value("wchar:"), value("write_bytes:"))
        }

        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let delta = "A streamed fragment of an answer";
        for visible in [false, true] {
            let mut store = Store::at(root.path().to_owned()).unwrap();
            let synchronous: u32 = store
                .db
                .pragma_query_value(None, "synchronous", |row| row.get(0))
                .unwrap();
            assert_eq!(synchronous, 0);
            store.settle();
            let before = io_bytes();
            // Eight provider deltas per 50 ms presentation tick, 128 ticks.
            // A hidden window does not request intermediate presentations.
            for _ in 0..128 {
                for _ in 0..8 {
                    store
                        .apply(Event::TextDelta {
                            id: "answer".into(),
                            role: Role::Assistant,
                            thinking: false,
                            delta: delta.into(),
                        })
                        .unwrap();
                }
                if visible {
                    store.window().unwrap();
                }
            }
            store
                .apply(Event::TurnFinished {
                    key: None,
                    outcome: crate::notifications::Kind::Succeeded,
                })
                .unwrap();
            let after = io_bytes();
            assert_eq!(wal_bytes(&store), 0);
            let expected = delta.repeat(1024);
            assert_eq!(
                store.field("answer", 0, 0, expected.len()).unwrap(),
                expected.as_bytes()
            );
            eprintln!(
                "visible={visible}: {} transcript bytes, {} write syscall bytes, {} write_bytes",
                delta.len() * 1024,
                after.0 - before.0,
                after.1 - before.1,
            );
        }
    }

    fn assert_copy(store: &Store, id: &str, expected: &str) {
        let source = store.copy_parent_source(id).unwrap().unwrap();
        let mut copied = String::new();
        loop {
            let page = store.text_copy(&source, copied.len() as u64).unwrap();
            copied.push_str(&page.text);
            if page.done {
                break;
            }
        }
        assert_eq!(copied, expected);
    }

    #[test]
    fn repeated_large_rewrites_bound_retained_wal_without_changing_transcript() {
        let root = tempfile::tempdir().unwrap();
        let mut store = Store::at(root.path().to_owned()).unwrap();
        for revision in 0..64 {
            let body = format!("{revision}:{}", "x".repeat(1024 * 1024));
            store
                .apply(Event::Item(history_item("same", &body)))
                .unwrap();
            let bytes = wal_bytes(&store);
            assert!(
                bytes <= WAL_LIMIT,
                "rewrite {revision} retained {bytes} WAL bytes"
            );
            assert_eq!(
                store.field("same", 0, 0, body.len()).unwrap(),
                body.as_bytes()
            );
            assert_copy(&store, "same", &body);
        }
        for (pragma, expected) in [
            ("synchronous", 0),
            ("cache_size", -PAGE_CACHE_BYTES / 1024),
            ("wal_autocheckpoint", 256),
            ("journal_size_limit", WAL_LIMIT as i64),
        ] {
            let actual: i64 = store
                .db
                .pragma_query_value(None, pragma, |row| row.get(0))
                .unwrap();
            assert_eq!(actual, expected, "{pragma}");
        }
    }

    fn page_cache_bytes(store: &Store) -> i64 {
        let (mut current, mut highwater) = (0, 0);
        // SAFETY: the handle belongs to the store's open connection, which
        // outlives this call.
        let status = unsafe {
            rusqlite::ffi::sqlite3_db_status(
                store.db.handle(),
                rusqlite::ffi::SQLITE_DBSTATUS_CACHE_USED,
                &mut current,
                &mut highwater,
                0,
            )
        };
        assert_eq!(status, rusqlite::ffi::SQLITE_OK);
        i64::from(current)
    }

    #[test]
    fn a_finished_turn_empties_the_wal_and_the_page_cache() {
        let root = tempfile::tempdir().unwrap();
        let mut store = Store::at(root.path().to_owned()).unwrap();
        store
            .apply(Event::Item(history_item("answer", &"text ".repeat(4096))))
            .unwrap();
        assert!(wal_bytes(&store) > 0);
        let finished = || Event::TurnFinished {
            key: None,
            outcome: crate::notifications::Kind::Succeeded,
        };
        // A reader's snapshot keeps the WAL; finishing the turn still succeeds.
        let reader = Connection::open(&store.reader.path).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        reader
            .query_row("SELECT count(*) FROM chunks", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        let events = store.apply(finished()).unwrap();
        assert!(matches!(events.as_slice(), [Event::TurnFinished { .. }]));
        assert!(wal_bytes(&store) > 0);
        drop(reader);
        store.apply(finished()).unwrap();
        assert_eq!(wal_bytes(&store), 0);
        store
            .apply(Event::Item(history_item(
                "more",
                &"more ".repeat(256 * 1024),
            )))
            .unwrap();
        let written = page_cache_bytes(&store);
        store.apply(finished()).unwrap();
        // Other tests' connections share the cache and may shrink it too, so
        // only the settled size is pinned.
        let settled = page_cache_bytes(&store);
        eprintln!("page cache: {written} bytes after writing, {settled} after the turn");
        assert!(settled <= 64 * 1024, "{settled}");
        assert_copy(&store, "answer", &"text ".repeat(4096));
    }

    #[test]
    fn large_commit_wal_held_by_a_reader_is_trimmed_when_buffered_text_flushes() {
        let root = tempfile::tempdir().unwrap();
        let mut store = Store::at(root.path().to_owned()).unwrap();
        let large = "large 🦀\n".repeat(1024 * 1024);
        store
            .apply(Event::Item(history_item("large", &large)))
            .unwrap();
        assert!(wal_bytes(&store) <= WAL_LIMIT);
        // A reader snapshot keeps the checkpoint from resetting the WAL.
        let reader = Connection::open(&store.reader.path).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        reader
            .query_row("SELECT count(*) FROM chunks", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        let mut pinned = "p".repeat(2 * 1024 * 1024);
        store
            .apply(Event::Item(history_item("pinned", &pinned)))
            .unwrap();
        let held = wal_bytes(&store);
        assert!(held > WAL_LIMIT);
        drop(reader);
        store
            .apply(Event::TextDelta {
                id: "pinned".into(),
                role: Role::Assistant,
                thinking: false,
                delta: " more".into(),
            })
            .unwrap();
        assert_eq!(wal_bytes(&store), held);
        store.flush_append().unwrap();
        assert!(store.pending_append_warning.is_none());
        assert!(wal_bytes(&store) <= WAL_LIMIT);
        pinned.push_str(" more");
        assert_copy(&store, "large", &large);
        assert_copy(&store, "pinned", &pinned);
    }

    #[test]
    fn buffered_text_warning_is_published_once_regardless_of_who_flushes() {
        let reloaded = Store::at(std::env::temp_dir()).unwrap();
        let readers: [fn(&mut Store, &Store); 4] = [
            |_, _| {}, // The next apply flushes the text.
            |store, _| {
                store.unread(&[]).unwrap();
            },
            |store, _| {
                store.window().unwrap();
            },
            |store, reloaded| {
                store.is_covered_by(reloaded).unwrap();
            },
        ];
        for read in readers {
            let mut store = Store::at(std::env::temp_dir()).unwrap();
            let delta = Event::TextDelta {
                id: "x".repeat(METADATA_LIMIT + 1),
                role: Role::Assistant,
                thinking: false,
                delta: "text".into(),
            };
            assert!(store.apply(delta).unwrap().is_empty());
            read(&mut store, &reloaded);

            let events = store.apply(Event::OpeningHistoryComplete).unwrap();
            assert!(matches!(
                events.as_slice(),
                [Event::Error { message, fatal: false }]
                    if message.ends_with("exceeds the 64 KiB identity budget and was not cached")
            ));
            assert!(
                store
                    .apply(Event::OpeningHistoryComplete)
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn diagnostic_backing_keeps_aggregate_disk_and_cache_limits_across_writes() {
        let mut store = Store::diagnostic_backing().unwrap();
        for revision in 0..4 {
            let body = format!("{revision}:{}", "x".repeat(1024 * 1024));
            store.put(history_item("same", &body), false).unwrap();
        }
        let mode: String = store
            .db
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
        for (pragma, expected) in [
            ("page_size", 4096i64),
            ("max_page_count", 3072),
            ("cache_size", -256),
            ("mmap_size", 0),
            ("journal_size_limit", 0),
            ("temp_store", 2),
        ] {
            let actual: i64 = store
                .db
                .pragma_query_value(None, pragma, |row| row.get(0))
                .unwrap();
            assert_eq!(actual, expected, "{pragma}");
        }
        assert!(!store.directory().join("transcript.sqlite-wal").exists());
        assert!(!store.directory().join("transcript.sqlite-shm").exists());
    }

    #[test]
    fn dropping_a_store_removes_ordinary_cache_but_preserves_unretired_actor_evidence() {
        use std::fs::OpenOptions;

        let root = tempfile::tempdir().unwrap();
        let ordinary = Store::at(root.path().to_owned()).unwrap();
        let ordinary_directory = ordinary.directory().to_owned();
        drop(ordinary);
        assert!(!ordinary_directory.exists());

        let runtime = tempfile::tempdir().unwrap();
        let mut retained = Store::at(root.path().to_owned()).unwrap();
        let transcript_directory = retained.directory().to_owned();
        let retained_directory = retained
            .retained_directory_at(runtime.path())
            .unwrap()
            .to_owned();
        assert!(transcript_directory.join("transcript.sqlite").is_file());
        assert!(!retained_directory.join("transcript.sqlite").exists());
        for directory in [&transcript_directory, &retained_directory] {
            assert_eq!(
                directory.metadata().unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        let mut journal = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(retained_directory.join("actor-journal.sqlite"))
            .unwrap();
        let retention =
            crate::transcript_cache::ActorJournalRetention::create(&retained_directory, &journal)
                .unwrap();
        journal
            .write_all(b"accepted input and unacknowledged outcome")
            .unwrap();
        journal.sync_all().unwrap();
        drop(journal);
        // An unrelated fork duplicates the lease description until exec. It
        // cannot extend Store ownership after the reducer has been dropped.
        let unrelated_fork = retained
            .retained_directory
            .as_ref()
            .unwrap()
            ._lease
            .try_clone()
            .unwrap();
        drop(retained);
        assert!(!transcript_directory.exists());
        assert_eq!(
            fs::read(retained_directory.join("actor-journal.sqlite")).unwrap(),
            b"accepted input and unacknowledged outcome"
        );
        assert_eq!(
            crate::transcript_cache::sweep(runtime.path())
                .unwrap()
                .count,
            0
        );

        // Only the journal owner can assert retirement/drain. Dropping Store
        // releases the lease, so its exact permit allows a later sweep.
        retention.allow_removal().unwrap();
        assert_eq!(
            crate::transcript_cache::sweep(runtime.path())
                .unwrap()
                .count,
            1
        );
        assert!(!retained_directory.exists());
        drop(unrelated_fork);
    }

    #[test]
    fn dropping_a_store_reclaims_an_exactly_retired_actor_journal() {
        let root = tempfile::tempdir().unwrap();
        let mut store = Store::at(root.path().to_owned()).unwrap();
        let directory = store.retained_directory_at(root.path()).unwrap().to_owned();
        let journal = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(directory.join("actor-journal.sqlite"))
            .unwrap();
        let retention =
            crate::transcript_cache::ActorJournalRetention::create(&directory, &journal).unwrap();
        retention.allow_removal().unwrap();
        drop(journal);
        drop(store);
        assert!(!directory.exists());
    }

    #[test]
    fn history_coverage_checks_hidden_rows_and_every_chunk_not_only_the_window() {
        let old = history_item("old-page", "older cached page");
        let large = history_item("large-tail", &"x".repeat(4 * 1024 * 1024));
        let mut resident = Store::new().unwrap();
        resident
            .apply(Event::History {
                items: vec![old.clone(), large.clone()],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        let window = resident.window().unwrap();
        assert!(
            window
                .items
                .iter()
                .all(|item| !item.id.starts_with("old-page"))
        );
        let empty = Store::new().unwrap();
        assert!(!resident.is_covered_by(&empty).unwrap());
        let mut missing_old = Store::new().unwrap();
        missing_old
            .apply(Event::History {
                items: vec![large.clone()],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        assert!(!resident.is_covered_by(&missing_old).unwrap());
        let mut changed = large.clone();
        if let ItemContent::Text { text, .. } = &mut changed.content {
            text.replace_range(..1, "y");
        }
        let mut changed_hidden_chunk = Store::new().unwrap();
        changed_hidden_chunk
            .apply(Event::History {
                items: vec![old.clone(), changed],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        assert!(!resident.is_covered_by(&changed_hidden_chunk).unwrap());
        let mut reordered = Store::new().unwrap();
        reordered
            .apply(Event::History {
                items: vec![large.clone(), old.clone()],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        assert!(!resident.is_covered_by(&reordered).unwrap());
        let mut unchanged = Store::new().unwrap();
        unchanged
            .apply(Event::History {
                items: vec![
                    old,
                    large,
                    history_item("additional", "new provider history"),
                ],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        assert!(resident.is_covered_by(&unchanged).unwrap());
    }

    #[test]
    fn history_coverage_preserves_child_payload_outside_parent_sql_rows() {
        let parent = history_item("parent", "saved parent body");
        let mut resident = Store::new().unwrap();
        let mut reloaded = Store::new().unwrap();
        for store in [&mut resident, &mut reloaded] {
            store
                .apply(Event::History {
                    items: vec![parent.clone()],
                    has_earlier: false,
                    unfetched: None,
                })
                .unwrap();
        }
        assert!(resident.is_covered_by(&reloaded).unwrap());
        assert!(!resident.child_files_seen);
        assert!(!resident.file_index_incomplete);
        resident.presented_children.insert(
            "retained-child".into(),
            vec![std::sync::Arc::new(history_item(
                "child-item",
                "child payload is outside the parent SQL coverage",
            ))],
        );
        assert!(!resident.is_covered_by(&reloaded).unwrap());
    }

    #[test]
    fn output_for_an_uncacheable_identity_remains_nonfatal() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let id = "x".repeat(METADATA_LIMIT + 1);
        let item = Item {
            id: id.clone(),
            role: Role::Assistant,
            started_at: None,
            at: None,
            content: ItemContent::Tool {
                name: "tool".into(),
                input: String::new(),
                output: "begin".into(),
                status: crate::chat::ToolStatus::Running,
            },
        };
        assert!(!store.apply(Event::Item(item)).unwrap().is_empty());
        assert!(
            !store
                .apply(Event::OutputDelta {
                    id,
                    offset: 5,
                    delta: " tail".into()
                })
                .unwrap()
                .is_empty()
        );
        store
            .apply(Event::Item(history_item("later", "provider still alive")))
            .unwrap();
        assert_eq!(store.window().unwrap().items[0].id, "later");
    }

    fn replay_claude_tool_input(bytes: usize) {
        use crate::chat::protocol::claude;
        use serde_json::json;

        let mut store = Store::new().unwrap();
        let fixture = tempfile::tempdir().unwrap();
        let (spec, mut adapter) = claude::create(&crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: fixture.path().into(),
                environment: [(
                    "CLAUDE_CONFIG_DIR".into(),
                    fixture.path().to_string_lossy().into_owned(),
                )]
                .into(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        })
        .unwrap();
        let initialize = adapter.initialize().unwrap();
        let response = adapter
            .receive(json!({"type":"control_response","response":{
                "subtype":"success","request_id":initialize.writes[0]["request_id"],"response":{}
            }}))
            .unwrap();
        assert!(response.events.contains(&Event::Ready(true)));
        let session_id = spec
            .arguments
            .iter()
            .find_map(|argument| argument.strip_prefix("--session-id="))
            .expect("fresh Claude launch must specify its session");
        let input = format!(r#"{{"text":"{}"}}"#, "x".repeat(bytes - 11));
        assert_eq!(input.len(), bytes);
        let mut apply = |store: &mut Store, event| {
            let frame = json!({"type":"stream_event","session_id":session_id,"event":event});
            let step = adapter.receive(frame).unwrap();
            assert!(step.events.iter().any(|event| matches!(event,
                Event::Session { id, title: None } if id == session_id
            )));
            for event in step.events {
                store.apply(event).unwrap();
            }
        };
        apply(
            &mut store,
            json!({"type":"message_start","message":{"id":"m"}}),
        );
        apply(
            &mut store,
            json!({"type":"content_block_start","index":0,
            "content_block":{"type":"tool_use","id":"call","name":"mcp__notes__save"}}),
        );
        store
            .db
            .execute_batch(
                "CREATE TEMP TABLE writes (
                     bytes INTEGER NOT NULL, inserted INTEGER NOT NULL,
                     replaced INTEGER NOT NULL
                 );
                 INSERT INTO writes VALUES (0, 0, 0);
                 CREATE TEMP TRIGGER counted_insert AFTER INSERT ON chunks BEGIN
                     UPDATE writes SET bytes=bytes+length(new.data), inserted=inserted+1;
                 END;
                 CREATE TEMP TRIGGER counted_delete AFTER DELETE ON chunks BEGIN
                     UPDATE writes SET replaced=replaced+length(old.data);
                 END;
                 CREATE TEMP TRIGGER counted_update AFTER UPDATE ON chunks BEGIN
                     UPDATE writes SET replaced=replaced+length(old.data);
                 END;",
            )
            .unwrap();
        for part in input.as_bytes().chunks(50) {
            apply(
                &mut store,
                json!({"type":"content_block_delta","index":0,
                "delta":{"type":"input_json_delta","partial_json":std::str::from_utf8(part).unwrap()}}),
            );
        }
        store.window().unwrap();
        let (inserted_bytes, inserted, replaced): (usize, usize, usize) = store
            .db
            .query_row("SELECT bytes, inserted, replaced FROM writes", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        assert_eq!(inserted_bytes, bytes);
        assert_eq!(replaced, 0);
        assert!(inserted <= bytes.div_ceil(APPEND_BATCH_BYTES - 49));
        assert_eq!(store.field("call", 0, 0, bytes).unwrap(), input.as_bytes());

        apply(&mut store, json!({"type":"content_block_stop","index":0}));
        assert_eq!(store.field("call", 0, 0, bytes).unwrap(), input.as_bytes());
        let total: usize = store
            .db
            .query_row("SELECT bytes FROM writes", [], |row| row.get(0))
            .unwrap();
        assert!(
            total <= 2 * bytes,
            "completion may write one canonical body"
        );
        let mut item: Item = store
            .db
            .query_row("SELECT metadata FROM items WHERE id='call'", [], |row| {
                row.get::<_, Vec<u8>>(0)
            })
            .map(|bytes| postcard::from_bytes(&bytes).unwrap())
            .unwrap();
        item.content = ItemContent::Tool {
            name: "mcp__notes__save".into(),
            input,
            output: String::new(),
            status: crate::chat::ToolStatus::Running,
        };
        let mut whole = Store::new().unwrap();
        whole
            .apply(Event::History {
                items: vec![item],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        assert!(store.is_covered_by(&whole).unwrap());
    }

    #[test]
    fn claude_tool_input_writes_each_fragment_once() {
        replay_claude_tool_input(200_000);
        replay_claude_tool_input(1_000_000);
    }

    #[test]
    fn restarted_tool_input_replaces_its_prefix_and_flushes_before_stopping() {
        let mut store = Store::new().unwrap();
        store
            .apply(Event::Item(Item {
                id: "call".into(),
                role: Role::Assistant,
                started_at: None,
                at: None,
                content: ItemContent::Tool {
                    name: "tool".into(),
                    input: "discarded input".into(),
                    output: "output so far".into(),
                    status: crate::chat::ToolStatus::Running,
                },
            }))
            .unwrap();
        for (offset, delta) in [(0, "α"), (2, "β")] {
            store
                .apply(Event::ToolInputDelta {
                    id: "call".into(),
                    offset,
                    delta: delta.into(),
                })
                .unwrap();
        }
        store.stop_running_steps().unwrap();
        assert!(matches!(
            &store.window().unwrap().items[0].content,
            ItemContent::Tool { input, output, status: crate::chat::ToolStatus::Stopped, .. }
                if input == "αβ" && output == "output so far"
        ));
    }

    #[test]
    fn output_appends_preserve_existing_chunks_and_final_rewrites() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let item = Item {
            id: "tool".into(),
            role: Role::Assistant,
            started_at: None,
            at: None,
            content: ItemContent::Tool {
                name: "shell".into(),
                input: "args".into(),
                output: "α".into(),
                status: crate::chat::ToolStatus::Running,
            },
        };
        store.apply(Event::Item(item.clone())).unwrap();
        for offset in [2, 4, 6] {
            store
                .apply(Event::OutputDelta {
                    id: "tool".into(),
                    offset,
                    delta: "β".into(),
                })
                .unwrap();
        }
        assert!(
            store
                .apply(Event::OutputDelta {
                    id: "tool".into(),
                    offset: 1,
                    delta: "bad".into()
                })
                .is_err()
        );
        let chunks: usize = store
            .db
            .query_row(
                "SELECT COUNT(*) FROM chunks WHERE id='tool' AND field=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(chunks, 4, "the original chunk survives each append");
        let window = store.window().unwrap();
        assert!(
            matches!(&window.items[0].content, ItemContent::Tool { input, output, .. } if input == "args" && output == "αβββ")
        );
        let mut rewritten = item;
        if let ItemContent::Tool { output, status, .. } = &mut rewritten.content {
            *output = "final replacement".into();
            *status = crate::chat::ToolStatus::Succeeded;
        }
        store.apply(Event::Item(rewritten)).unwrap();
        assert!(
            matches!(&store.window().unwrap().items[0].content, ItemContent::Tool { output, .. } if output == "final replacement")
        );
    }

    #[test]
    fn resident_window_reuses_unchanged_bodies_and_pages_resynchronize() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store
            .apply(Event::Item(history_item(
                "fixed",
                &"x".repeat(PART_BYTES / 2),
            )))
            .unwrap();
        store
            .apply(Event::Item(history_item("live", "begin")))
            .unwrap();
        let mut previous = store.window().unwrap().items;
        let fixed = previous[0].clone();
        let live = previous[1].clone();
        store
            .apply(Event::TextDelta {
                id: "live".into(),
                role: Role::Assistant,
                thinking: false,
                delta: " tail".into(),
            })
            .unwrap();
        let window = store.window_reusing(&mut previous).unwrap();
        assert!(
            previous.is_empty(),
            "a successful window transfers the resident view"
        );
        assert!(std::sync::Arc::ptr_eq(&fixed, &window.items[0]));
        assert!(!std::sync::Arc::ptr_eq(&live, &window.items[1]));
        assert!(matches!(&live.content, ItemContent::Text { text, .. } if text == "begin"));
        assert_eq!(window.changes.len(), 1);
        assert!(
            matches!(&window.changes[0], crate::chat::presentation::ItemChange::Append { offset: 5, suffix, .. } if suffix == " tail")
        );
        previous = window.items;
        store
            .apply(Event::Item(history_item(
                "huge",
                &"λ".repeat(PART_BYTES * 16),
            )))
            .unwrap();
        let mut latest = store.window_reusing(&mut previous).unwrap();
        assert!(
            latest
                .items
                .iter()
                .any(|item| item.id.contains(":native-part:"))
        );
        let baseline = crate::chat::Snapshot {
            generation: 1,
            items: latest.items.clone(),
            ..Default::default()
        };
        store.earlier().unwrap();
        let earlier = store.window_reusing(&mut latest.items).unwrap();
        let replayed = crate::chat::presentation::Presentation {
            file_changes_unchanged: false,
            children: Vec::new(),
            base_generation: 1,
            metadata: crate::chat::Snapshot {
                generation: 2,
                ..Default::default()
            },
            order: earlier.items.iter().map(|item| item.id.clone()).collect(),
            changes: earlier.changes,
        }
        .apply(&baseline)
        .unwrap();
        assert_eq!(replayed.items, earlier.items);
    }
    #[test]
    fn unchanged_paged_window_preserves_every_retained_item() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store
            .apply(Event::Item(history_item("paged", &"λ".repeat(PART_BYTES))))
            .unwrap();
        let mut previous = store.window().unwrap().items;
        let retained = previous.clone();
        assert!(retained.len() > 1);
        let window = store.window_reusing(&mut previous).unwrap();
        assert!(previous.is_empty());
        assert!(window.changes.is_empty());
        assert_eq!(retained.len(), window.items.len());
        for (before, after) in retained.iter().zip(&window.items) {
            assert!(std::sync::Arc::ptr_eq(before, after));
        }
    }

    #[test]
    fn rejected_window_preserves_residents_after_an_unchanged_item() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for id in ["older", "newer"] {
            store.apply(Event::Item(history_item(id, id))).unwrap();
        }
        let mut previous = store.window().unwrap().items;
        let retained = previous.clone();
        // Descending iteration first reuses the newer item, then encounters
        // malformed older metadata. No partial result may consume residents.
        store
            .db
            .execute(
                "UPDATE items SET metadata=?1 WHERE id='older'",
                [vec![0xff_u8]],
            )
            .unwrap();
        assert!(store.window_reusing(&mut previous).is_err());
        assert_eq!(retained.len(), previous.len());
        for (before, after) in retained.iter().zip(&previous) {
            assert!(std::sync::Arc::ptr_eq(before, after));
        }
    }

    fn history_item(id: &str, body: &str) -> Item {
        Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Text {
                text: body.into(),
                thinking: false,
                phase: Phase::Final,
            },
            started_at: None,
            at: None,
        }
    }
    fn ids(store: &mut Store) -> Vec<String> {
        store
            .window()
            .unwrap()
            .items
            .into_iter()
            .map(|item| item.id.clone())
            .collect()
    }

    /// The prompt the daemon sends to carry on a turn an update stopped is
    /// stored as cagents' note, whether it arrives live or as history, so
    /// no reader shows it as the person's message. The person's own prompt
    /// beside it stays theirs.
    #[test]
    fn the_prompt_cagents_sent_is_kept_as_its_note() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store
            .apply(Event::History {
                items: vec![
                    opening_item("asked", "Fix the login bug"),
                    opening_item("replayed", crate::chat::CONTINUE_AFTER_UPDATE),
                ],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        store
            .apply(Event::Item(opening_item(
                "live",
                crate::chat::CONTINUE_AFTER_UPDATE,
            )))
            .unwrap();
        let items = store.window().unwrap().items;
        let content = |id: &str| {
            items
                .iter()
                .find(|item| item.id == id)
                .map(|item| item.content.clone())
                .unwrap()
        };
        assert!(matches!(
            content("asked"),
            ItemContent::Text { text, .. } if text == "Fix the login bug"
        ));
        for id in ["replayed", "live"] {
            assert_eq!(
                content(id),
                ItemContent::Delivery {
                    kind: crate::chat::DeliveryKind::Notice,
                    from: String::new(),
                    sender: String::new(),
                    summary: crate::chat::CONTINUED_AFTER_UPDATE_NOTICE.into(),
                    body: crate::chat::CONTINUE_AFTER_UPDATE.into(),
                },
                "{id}"
            );
        }
    }

    /// Paging slides the window by half: the half a reader paging that way
    /// is in stays loaded, so what is on screen never leaves the window.
    #[test]
    fn bounded_history_pages_slide_by_half_and_continue_in_both_directions() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for n in 0..400 {
            store
                .apply(Event::Item(history_item(&format!("row-{n:03}"), "message")))
                .unwrap();
        }
        let latest = store.window().unwrap();
        assert_eq!(latest.items.len(), WINDOW_ITEMS);
        assert!(!latest.has_later);
        let mut page = latest.items;
        for _ in 0..2 {
            store.earlier().unwrap();
            let older = store.window().unwrap();
            assert!(older.items.ends_with(&page[..=page.len() / 2]));
            assert_eq!(older.items.len(), WINDOW_ITEMS);
            assert!(older.items[0].id < page[0].id);
            assert!(older.has_later);
            page = older.items;
        }
        assert_eq!(page[0].id, "row-146");
        for _ in 0..4 {
            store.later().unwrap();
            let next = store.window().unwrap();
            assert!(next.items.starts_with(&page[page.len() / 2..]));
            assert!(next.items.len() <= WINDOW_ITEMS);
            page = next.items;
            if !next.has_later {
                assert_eq!(page.last().unwrap().id, "row-399");
                return;
            }
        }
        panic!("forward paging never reached cached live end");
    }

    /// Each window says how much cached history lies on either side of it,
    /// and a seek moves it straight to an item anywhere in that history.
    #[test]
    fn windows_count_the_history_around_them_and_seek_reaches_any_item() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for n in 0..400 {
            store
                .apply(Event::Item(history_item(&format!("row-{n:03}"), "message")))
                .unwrap();
        }
        let latest = store.window().unwrap();
        assert_eq!(
            latest.history,
            crate::chat::HistoryExtent {
                before: 400 - WINDOW_ITEMS as u64,
                after: 0,
                // Items cached live have no provider history before them.
                unfetched: Some(0),
            }
        );
        store.seek(100).unwrap();
        let middle = store.window().unwrap();
        let first = 100 - WINDOW_ITEMS / 4;
        assert_eq!(middle.items[0].id, format!("row-{first:03}"));
        assert!(middle.items.iter().any(|item| item.id == "row-100"));
        assert!(middle.has_later);
        assert_eq!(middle.history.before, first as u64);
        assert_eq!(
            middle.history.total(middle.items.len()),
            400,
            "the window and the history around it are the whole conversation"
        );
        // Paging on from a seek slides as from any other window.
        store.earlier().unwrap();
        let earlier = store.window().unwrap();
        assert!(earlier.history.before < middle.history.before);
        assert_eq!(earlier.history.total(earlier.items.len()), 400);
        store.seek(0).unwrap();
        let start = store.window().unwrap();
        assert_eq!(start.items[0].id, "row-000");
        assert_eq!(start.history.before, 0);
        // Near the end, a seek is the latest window.
        store.seek(390).unwrap();
        let end = store.window().unwrap();
        assert!(!end.has_later);
        assert_eq!(end.items.last().unwrap().id, "row-399");
        assert_eq!(end.history.after, 0);
    }

    /// A reader who scrolled up into the newest window of a live turn, which
    /// the UI says with a seek there, keeps what they are reading while items
    /// keep arriving: the window stops following until the reader returns to
    /// the end. Following, it pushed their rows out into the space standing
    /// for unloaded history, where no gesture asked for them back.
    #[test]
    fn a_reader_away_from_the_end_keeps_their_window_as_the_turn_grows() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for n in 0..300 {
            store
                .apply(Event::Item(history_item(&format!("row-{n:03}"), "step")))
                .unwrap();
        }
        let shown = store.window().unwrap();
        let first = shown.items[0].id.clone();
        assert_eq!(first, format!("row-{:03}", 300 - WINDOW_ITEMS));
        // The reader scrolled up within it.
        assert_eq!(store.seek(299).unwrap(), PageResult::Cached);
        assert!(!store.dirty, "holding the window shown rebuilds nothing");
        for n in 300..340 {
            store
                .apply(Event::Item(history_item(&format!("row-{n:03}"), "step")))
                .unwrap();
        }
        let held = store.window().unwrap();
        assert_eq!(held.items[0].id, first, "what the reader read stays");
        assert_eq!(held.items.last().unwrap().id, "row-299");
        assert!(held.has_later);
        assert_eq!(held.history.before, 300 - WINDOW_ITEMS as u64);
        assert_eq!(held.history.after, 40);
        assert_eq!(held.history.total(held.items.len()), 340);
        // Paging on toward the end reaches it, and stays where that page
        // starts as more arrives.
        assert_eq!(store.later().unwrap(), PageResult::Cached);
        let reached = store.window().unwrap();
        assert!(!reached.has_later);
        assert_eq!(reached.items.last().unwrap().id, "row-339");
        let start = reached.items[0].id.clone();
        // That page has room, which what arrives fills, and then it holds.
        for n in 340..340 + WINDOW_ITEMS {
            store
                .apply(Event::Item(history_item(&format!("row-{n:03}"), "step")))
                .unwrap();
            let grown = store.window().unwrap();
            assert!(
                grown.items[0].id <= start,
                "{} dropped what the reader was shown",
                grown.items[0].id
            );
        }
        let outgrown = store.window().unwrap();
        assert!(outgrown.has_later);
        // Back at the end, the window follows again.
        store.latest();
        let latest = store.window().unwrap();
        assert!(!latest.has_later);
        let newest = format!("row-{:03}", 339 + WINDOW_ITEMS);
        assert_eq!(latest.items.last().unwrap().id, newest);
        store
            .apply(Event::Item(history_item("row-999", "step")))
            .unwrap();
        let following = store.window().unwrap();
        assert!(!following.has_later);
        assert_eq!(following.items.last().unwrap().id, "row-999");
    }

    /// A reader who scrolls up within a message too long for one window, at
    /// the end of the conversation, keeps the part they are reading. Rebuilt
    /// around that message, the window went back to its start and ended
    /// inside it, so newer history was left unloaded below the reader.
    #[test]
    fn a_seek_within_a_long_newest_message_holds_the_window_shown() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for n in 0..10 {
            store
                .apply(Event::Item(history_item(&format!("row-{n:03}"), "step")))
                .unwrap();
        }
        let long = "a long line of output\n".repeat(WINDOW_BYTES / 16);
        store
            .apply(Event::Item(history_item("long", &long)))
            .unwrap();
        let shown = store.window().unwrap();
        assert!(!shown.has_later);
        assert_eq!(shown.history.before, 10, "only the long message is shown");
        let ids: Vec<_> = shown.items.iter().map(|item| item.id.clone()).collect();
        assert_ne!(
            ids[0], "long",
            "the window ends with the message's last parts"
        );
        // The UI holds the window on its newest item when the reader leaves
        // the end.
        assert_eq!(store.seek(10).unwrap(), PageResult::Cached);
        assert!(!store.dirty, "holding the window shown rebuilds nothing");
        let held = store.window().unwrap();
        assert_eq!(
            held.items
                .iter()
                .map(|item| item.id.clone())
                .collect::<Vec<_>>(),
            ids
        );
        assert!(!held.has_later);
        assert_eq!(held.history.after, 0);
        // A window read on from before the message ends inside it. The rest
        // of the message is later history the UI leaves space for, though no
        // later item is left to count.
        assert_eq!(store.seek(0).unwrap(), PageResult::Cached);
        let start = store.window().unwrap();
        assert_eq!(start.history.before, 0);
        assert!(start.has_later);
        assert_eq!(start.history.after, 0);
    }

    /// A reader who asks for the newest history and moves on before it is
    /// built is not shown the window they left: the window that is built is
    /// the one around where they went.
    #[test]
    fn a_seek_before_the_newest_window_is_built_goes_where_the_reader_went() {
        for (sought, newest) in [(200, false), (300, true)] {
            let mut store = Store::at(std::env::temp_dir()).unwrap();
            for n in 0..400 {
                store
                    .apply(Event::Item(history_item(&format!("row-{n:03}"), "step")))
                    .unwrap();
            }
            store.window().unwrap();
            assert_eq!(store.seek(10).unwrap(), PageResult::Cached);
            let early = store.window().unwrap();
            assert!(early.has_later);
            assert!(early.items.iter().any(|item| item.id == "row-010"));
            store.latest();
            assert_eq!(store.seek(sought).unwrap(), PageResult::Cached);
            let window = store.window().unwrap();
            let id = format!("row-{sought:03}");
            assert!(
                window.items.iter().any(|item| item.id == id),
                "the window shows item {sought}"
            );
            assert_eq!(!window.has_later, newest);
        }
    }

    /// A held window with room for what arrives shows it, and the reader's
    /// place survives the ordinal rebalance a crowded insert forces.
    #[test]
    fn a_held_window_with_room_grows_and_survives_rebalancing() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for n in 0..20 {
            store
                .apply(Event::Item(history_item(&format!("row-{n:03}"), "step")))
                .unwrap();
        }
        store.window().unwrap();
        assert_eq!(store.seek(5).unwrap(), PageResult::Cached);
        for n in 20..30 {
            store
                .apply(Event::Item(history_item(&format!("row-{n:03}"), "step")))
                .unwrap();
        }
        let grown = store.window().unwrap();
        assert_eq!(grown.items.len(), 30);
        assert!(!grown.has_later);
        store.rebalance().unwrap();
        for n in 30..WINDOW_ITEMS + 10 {
            store
                .apply(Event::Item(history_item(&format!("row-{n:03}"), "step")))
                .unwrap();
        }
        let full = store.window().unwrap();
        assert_eq!(full.items[0].id, "row-000");
        assert!(full.has_later);
        assert_eq!(
            full.history.total(full.items.len()),
            WINDOW_ITEMS as u64 + 10
        );
    }

    #[test]
    fn deleting_the_tail_reanchors_a_forward_window() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store
            .put(history_item("completed", "The previous reply"), false)
            .unwrap();
        store
            .put(
                history_item("undelivered", &"x".repeat(WINDOW_BYTES * 4)),
                false,
            )
            .unwrap();
        store.window().unwrap();
        for _ in 0..2 {
            store.earlier().unwrap();
            store.window().unwrap();
        }
        store.later().unwrap();
        let draft = store.window().unwrap();
        assert!(draft.has_later);
        assert_eq!(
            store.forward.unwrap().0,
            store.ordinal("undelivered").unwrap().unwrap()
        );

        store
            .apply(Event::ItemsRemoved {
                ids: vec!["undelivered".into()],
            })
            .unwrap();
        let remaining = store.window().unwrap();
        assert_eq!(remaining.items.len(), 1);
        assert_eq!(remaining.items[0].id, "completed");
        assert!(!remaining.has_earlier && !remaining.has_later);
    }

    #[test]
    fn history_extents_follow_inserts_removals_and_ordinal_rebalancing() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for index in 0..300 {
            store
                .put(history_item(&format!("row-{index:03}"), "message"), false)
                .unwrap();
        }
        store
            .apply(Event::History {
                items: vec![history_item("row-041", "overlap")],
                has_earlier: true,
                unfetched: Some(100),
            })
            .unwrap();
        assert_eq!(store.window().unwrap().history.unfetched, Some(59));
        store.seek(100).unwrap();
        let before = store.window().unwrap();
        store.put(history_item("older", "older"), true).unwrap();
        store.put(history_item("newer", "newer"), false).unwrap();
        store
            .apply(Event::ItemsRemoved {
                ids: vec!["row-003".into(), "row-299".into(), "missing".into()],
            })
            .unwrap();
        let edited = store.window().unwrap();
        assert_eq!(edited.history, before.history);
        store.rebalance().unwrap();
        let remapped = store.window().unwrap();
        assert_eq!(remapped.history, edited.history);
        assert_eq!(remapped.items, edited.items);
        store
            .apply(Event::Reset {
                reason: "reset".into(),
            })
            .unwrap();
        assert!(store.seek(0).is_err());
        assert_eq!(store.window().unwrap().history.total(0), 0);
    }

    #[test]
    fn repeating_a_seek_keeps_a_single_row_window_on_the_requested_item() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for index in 0..3 {
            store
                .put(image(&format!("image-{index}"), 16, 2_500_000), false)
                .unwrap();
        }
        for _ in 0..2 {
            assert_eq!(store.seek(0).unwrap(), PageResult::Cached);
            let window = store.window().unwrap();
            assert_eq!(window.items.len(), 1);
            assert_eq!(window.items[0].id, "image-0");
            assert_eq!(window.history.after, 2);
        }
    }

    /// Inline images just before the sought item count against the quarter
    /// of the window that goes before it, as the window charges them.
    #[test]
    fn a_seek_past_large_images_reaches_its_item() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for n in 0..200 {
            let id = format!("row-{n:03}");
            let item = match n {
                100 | 105 | 110 => image(&id, 5, 1_200_000 + n * 1_000),
                // Newest images the latest window cannot reach past, so the
                // seek places the window itself.
                190 | 195 => image(&id, 5, 1_600_000),
                _ => history_item(&id, "message"),
            };
            store.apply(Event::Item(item)).unwrap();
        }
        store.seek(120).unwrap();
        let window = store.window().unwrap();
        assert!(
            window.items.iter().any(|item| item.id == "row-120"),
            "{:?}",
            window.items.iter().map(|item| &item.id).collect::<Vec<_>>()
        );
        assert_eq!(window.items[0].id, "row-111", "the images stay before it");
    }

    fn image(id: &str, description: usize, data: usize) -> Item {
        Item {
            id: id.into(),
            role: Role::Assistant,
            at: None,
            started_at: None,
            content: ItemContent::Image {
                path: "x".repeat(data),
                description: "d".repeat(description),
                reference: None,
            },
        }
    }

    /// The items before a sought one leave room for it: one nearly as large
    /// as a window is in the window, after as many of them as fit beside it.
    #[test]
    fn a_seek_leaves_room_for_a_large_sought_item() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let body = "x".repeat(24 * 1024);
        for n in 0..60 {
            let id = format!("row-{n:03}");
            let item = match n {
                50 => image(&id, 16, 2_400_000),
                // Newest images the latest window cannot reach past, so the
                // seek places the window itself.
                58 | 59 => image(&id, 16, 1_600_000),
                _ => history_item(&id, &body),
            };
            store.apply(Event::Item(item)).unwrap();
        }
        store.seek(50).unwrap();
        let window = store.window().unwrap();
        let ids: Vec<_> = window.items.iter().map(|item| item.id.as_str()).collect();
        let at = ids.iter().position(|id| *id == "row-050");
        let at = at.unwrap_or_else(|| panic!("{ids:?}"));
        assert!(at > 0, "the items that fit beside it go before it: {ids:?}");
        let ItemContent::Image { path, .. } = &window.items[at].content else {
            panic!("{:?}", window.items[at]);
        };
        assert_eq!(path.len(), 2_400_000, "its image is shown whole");
    }

    /// An image whose description is paged repeats its attachment in each of
    /// its rows, and a seek counts it in each: counted once, the image before
    /// the sought one would fit the quarter of the window that goes before it.
    #[test]
    fn a_seek_counts_a_paged_images_attachment_in_each_of_its_rows() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for n in 0..60 {
            let id = format!("row-{n:03}");
            let item = match n {
                49 => image(&id, 4 * PART_BYTES, 200_000),
                50 => image(&id, 16, 1_750_000),
                // Newest images the latest window cannot reach past, so the
                // seek places the window itself.
                58 | 59 => image(&id, 16, 1_600_000),
                _ => history_item(&id, "message"),
            };
            store.apply(Event::Item(item)).unwrap();
        }
        store.seek(50).unwrap();
        let window = store.window().unwrap();
        let ids: Vec<_> = window.items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids.first(), Some(&"row-050"), "{ids:?}");
    }

    /// Near the end, a seek is answered by the latest window only when that
    /// window holds the item: newest items too large for it to reach back
    /// that far leave the item to an ordinary seek.
    #[test]
    fn a_seek_near_the_end_takes_the_latest_window_only_where_it_reaches() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let body = "x".repeat(64 * 1024);
        for n in 0..150 {
            store
                .apply(Event::Item(history_item(&format!("row-{n:03}"), &body)))
                .unwrap();
        }
        let latest = store.window().unwrap();
        assert!(latest.items.len() < WINDOW_ITEMS / 2, "the bytes bound it");
        let reached = 150 - latest.items.len();
        // Within the last half-window of items, but before the latest window.
        let sought = 150 - WINDOW_ITEMS / 2 + 4;
        assert!(sought < reached);
        store.seek(sought as u64).unwrap();
        let window = store.window().unwrap();
        assert!(
            window
                .items
                .iter()
                .any(|item| item.id == format!("row-{sought:03}"))
        );
        assert!(window.has_later);
        // One the latest window holds is answered by it.
        store.seek(reached as u64 + 1).unwrap();
        let window = store.window().unwrap();
        assert!(!window.has_later);
        assert_eq!(window.items.last().unwrap().id, "row-149");
    }

    /// A window of large items holds fewer than the quarter of a window a
    /// seek would otherwise start before its item, and still reaches it.
    #[test]
    fn a_seek_among_large_items_reaches_its_item() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let body = "x".repeat(100 * 1024);
        for n in 0..110 {
            store
                .apply(Event::Item(history_item(&format!("row-{n:03}"), &body)))
                .unwrap();
        }
        store.seek(40).unwrap();
        let window = store.window().unwrap();
        assert!(
            window.items.len() <= WINDOW_ITEMS / 4,
            "the bytes bound the window"
        );
        assert!(window.items.iter().any(|item| item.id == "row-040"));
        assert!(window.history.before > 40 - WINDOW_ITEMS as u64 / 4);
        assert_eq!(window.history.total(window.items.len()), 110);
    }

    /// History the provider has not handed over is counted as it reported
    /// it, after what the cache already holds of it from an earlier run.
    #[test]
    fn windows_count_the_history_the_provider_still_holds() {
        let messages = |start, end| {
            (start..end)
                .map(|n| history_item(&format!("row-{n:03}"), "message"))
                .collect::<Vec<_>>()
        };
        let page = |items, unfetched| Event::History {
            items,
            has_earlier: true,
            unfetched,
        };
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store.apply(page(messages(300, 400), Some(300))).unwrap();
        let newest = store.window().unwrap();
        assert_eq!(newest.history.unfetched, Some(300));
        assert_eq!(
            newest.history.earlier(),
            newest.history.before + 300,
            "the history before the window is what is cached and what is not"
        );
        // A provider that cannot tell still says that there is more.
        store.apply(page(messages(250, 300), None)).unwrap();
        let unknown = store.window().unwrap();
        assert_eq!(unknown.history.unfetched, None);
        assert!(unknown.has_earlier);
        store.apply(page(messages(200, 250), Some(200))).unwrap();
        assert_eq!(store.window().unwrap().history.unfetched, Some(200));

        // A later run of the provider starts again from its newest page,
        // and counts the history this cache already holds as not handed over.
        store.apply(page(messages(300, 400), Some(300))).unwrap();
        store.latest();
        let resumed = store.window().unwrap();
        assert_eq!(
            resumed.history.unfetched,
            Some(200),
            "the 100 rows before the newest page that are cached are not counted twice"
        );
        assert_eq!(
            resumed.history.earlier() + resumed.items.len() as u64,
            400,
            "the window and the history before it are the whole conversation"
        );
        // A provider that says it has nothing more holds nothing unfetched,
        // and neither does one that is reset.
        store
            .apply(Event::History {
                items: messages(0, 200),
                has_earlier: false,
                unfetched: Some(7),
            })
            .unwrap();
        assert_eq!(store.window().unwrap().history.unfetched, Some(0));
        store
            .apply(Event::Reset {
                reason: String::new(),
            })
            .unwrap();
        assert_eq!(store.window().unwrap().history.unfetched, Some(0));
    }

    /// A slide whose kept half fills the byte budget would hold nothing new,
    /// so it pages from the old edge instead and still reaches earlier rows.
    #[test]
    fn a_slide_with_no_room_beside_its_kept_half_still_makes_progress() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store
            .apply(Event::Item(history_item("older", &"o".repeat(PART_BYTES))))
            .unwrap();
        store
            .apply(Event::Item(history_item(
                "big",
                &"b".repeat(23 * PART_BYTES),
            )))
            .unwrap();
        for n in 0..30 {
            store
                .apply(Event::Item(history_item(&format!("small-{n:02}"), "s")))
                .unwrap();
        }
        let latest = store.window().unwrap();
        assert_eq!(latest.items[0].id, "big");
        assert!(latest.has_earlier);
        store.earlier().unwrap();
        let older = store.window().unwrap();
        assert_eq!(older.items[0].id, "older");
        assert_eq!(older.items[1].id, "big");
        assert!(older.has_later);
    }

    #[test]
    fn later_at_live_end_is_idempotent_without_replacing_the_displayed_window() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for id in ["older", "newer"] {
            store.apply(Event::Item(history_item(id, id))).unwrap();
        }
        let page = store.window().unwrap();
        assert_eq!(store.later().unwrap(), PageResult::AlreadyAtEdge);
        assert!(!store.dirty);
        assert_eq!(store.window().unwrap().items, page.items);
    }

    #[test]
    fn earlier_at_start_is_idempotent_without_replacing_the_displayed_window() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for id in ["older", "newer"] {
            store.apply(Event::Item(history_item(id, id))).unwrap();
        }
        let page = store.window().unwrap();
        assert!(!page.has_earlier);
        assert_eq!(store.earlier().unwrap(), PageResult::AlreadyAtEdge);
        assert!(!store.dirty);
        assert_eq!(store.window().unwrap().items, page.items);
    }

    #[test]
    fn window_sized_attachment_does_not_stall_pagination_overlap() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store
            .apply(Event::Item(history_item("older", &"o".repeat(PART_BYTES))))
            .unwrap();
        store
            .apply(Event::Item(Item {
                id: "image".into(),
                role: Role::Assistant,
                at: None,
                started_at: None,
                content: ItemContent::Image {
                    path: "x".repeat(WINDOW_BYTES - 32 * 1024),
                    description: "image".into(),
                    reference: None,
                },
            }))
            .unwrap();
        store
            .apply(Event::Item(history_item("newer", &"n".repeat(PART_BYTES))))
            .unwrap();
        assert_eq!(store.window().unwrap().items[0].id, "newer");
        store.earlier().unwrap();
        assert_eq!(store.window().unwrap().items[0].id, "image");
        store.earlier().unwrap();
        assert_eq!(store.window().unwrap().items[0].id, "older");
        store.later().unwrap();
        assert_eq!(store.window().unwrap().items[0].id, "image");
        store.later().unwrap();
        assert_eq!(store.window().unwrap().items[0].id, "newer");
    }

    #[test]
    fn forward_page_rebuild_and_reverse_preserve_both_cursors() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for n in 0..500 {
            store
                .apply(Event::Item(history_item(&format!("row-{n:03}"), "message")))
                .unwrap();
        }
        store.window().unwrap();
        for _ in 0..3 {
            store.earlier().unwrap();
            store.window().unwrap();
        }
        store.later().unwrap();
        let page = store.window().unwrap();
        let cursors = (store.first, store.newest);
        let mut residents = page.items.clone();
        let rebuilt = store.window_reusing(&mut residents).unwrap();
        assert_eq!(rebuilt.items, page.items);
        assert_eq!((store.first, store.newest), cursors);
        store.earlier().unwrap();
        let previous = store.window().unwrap();
        assert!(
            previous
                .items
                .ends_with(&page.items[..=page.items.len() / 2])
        );
        assert!(previous.items.first().unwrap().id < page.items.first().unwrap().id);
    }

    fn rows(start: usize, end: usize) -> Vec<Item> {
        (start..end)
            .map(|n| history_item(&format!("row-{n:03}"), "message"))
            .collect()
    }

    /// A window with room keeps everything it shows and grows into the
    /// provider's earlier page. Only a full window slides by half, and the
    /// live tail survives paging back and forth.
    #[test]
    fn provider_history_grows_a_window_with_room_and_live_tail_survives_forward_navigation() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store
            .apply(Event::History {
                items: rows(200, 250),
                has_earlier: true,
                unfetched: None,
            })
            .unwrap();
        let initial = store.window().unwrap();
        assert_eq!(store.earlier().unwrap(), PageResult::AskProvider);
        assert!(store.pending_earlier.is_none(), "a window with room grows");
        store
            .apply(Event::History {
                items: rows(0, 200),
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        let grown = store.window().unwrap();
        assert!(grown.items.ends_with(&initial.items));
        assert_eq!(grown.items.len(), WINDOW_ITEMS);
        assert_eq!(grown.items[0].id, "row-122");
        assert!(grown.has_earlier);
        assert!(!grown.has_later);
        // Full now, so the cached history before it slides it by half.
        assert_eq!(store.earlier().unwrap(), PageResult::Cached);
        let older = store.window().unwrap();
        assert!(
            older
                .items
                .ends_with(&grown.items[..=grown.items.len() / 2])
        );
        assert_eq!(older.items[0].id, "row-059");
        store
            .apply(Event::Item(history_item(
                "row-250",
                "live arrived while reading history",
            )))
            .unwrap();
        let held = store.window().unwrap();
        assert_eq!(held.items, older.items);
        store.later().unwrap();
        let recent = store.window().unwrap();
        assert!(
            recent
                .items
                .starts_with(&older.items[older.items.len() / 2..])
        );
        assert_eq!(recent.items.last().unwrap().id, "row-250");
        assert!(!recent.has_later);
        assert!(store.forward.is_none());
        store
            .apply(Event::Item(history_item("row-251", "live resumes")))
            .unwrap();
        assert_eq!(store.window().unwrap().items.last().unwrap().id, "row-251");
    }

    /// A provider's page can amount to a few rows, as when its records are
    /// mostly tool calls and bookkeeping the transcript does not show. The
    /// window asks for earlier pages itself until its budget is met: one at a
    /// time, only once the window has been read, and not again after a
    /// request fails.
    #[test]
    fn a_window_with_room_asks_for_earlier_pages_until_its_budget_is_met() {
        const PAGE: usize = 10;
        const TOTAL: usize = 300;
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store
            .apply(Event::History {
                items: rows(TOTAL - PAGE, TOTAL),
                has_earlier: true,
                unfetched: None,
            })
            .unwrap();
        assert!(!store.fill(), "nothing is asked before the window is read");
        assert_eq!(store.window().unwrap().items.len(), PAGE);
        let mut start = TOTAL - PAGE;
        let mut pages = 0;
        while store.fill() {
            assert!(!store.fill(), "one page at a time");
            assert!(!store.wants_fill());
            pages += 1;
            start -= PAGE;
            store
                .apply(Event::History {
                    items: rows(start, start + PAGE),
                    has_earlier: start > 0,
                    unfetched: None,
                })
                .unwrap();
            assert!(!store.fill(), "a page waits for the window to be read");
            let window = store.window().unwrap();
            assert_eq!(window.items.last().unwrap().id, "row-299");
            assert!(!window.has_later);
        }
        // Until the cache holds more than the window can show.
        assert_eq!(pages, (WINDOW_ITEMS + 1).div_ceil(PAGE) - 1);
        let window = store.window().unwrap();
        assert_eq!(window.items.len(), WINDOW_ITEMS);
        assert_eq!(
            window.items[0].id,
            format!("row-{:03}", TOTAL - WINDOW_ITEMS)
        );
        assert!(window.has_earlier);
        assert!(!store.fill(), "a full window asks for nothing more");

        // A request that fails is not retried until a page arrives.
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store
            .apply(Event::History {
                items: rows(290, 300),
                has_earlier: true,
                unfetched: None,
            })
            .unwrap();
        store.window().unwrap();
        assert!(store.fill());
        store.apply(Event::HistoryLoading(false)).unwrap();
        store.window().unwrap();
        assert!(!store.fill());
        assert!(!store.adopt_fill(), "nothing is on its way for a reader");
        // A page the reader asked for clears it.
        assert_eq!(store.earlier().unwrap(), PageResult::AskProvider);
        store
            .apply(Event::History {
                items: rows(280, 290),
                has_earlier: true,
                unfetched: None,
            })
            .unwrap();
        assert_eq!(store.window().unwrap().items.len(), 20);
        assert!(store.fill());
        // A provider that answers later ends a failed request, then reports
        // its error. Nobody asked for this page, so nobody is shown it.
        store.apply(Event::HistoryLoading(true)).unwrap();
        store.apply(Event::HistoryLoading(false)).unwrap();
        assert!(
            store
                .apply(Event::HistoryError("refused".into()))
                .unwrap()
                .is_empty()
        );
        assert!(!store.fill());
        // The next error is someone else's.
        assert_eq!(
            store.apply(Event::HistoryError("later".into())).unwrap(),
            [Event::HistoryError("later".into())]
        );
        // A page that a reader adopts while it is on its way is theirs: its
        // failure is shown.
        store
            .apply(Event::History {
                items: rows(270, 280),
                has_earlier: true,
                unfetched: None,
            })
            .unwrap();
        store.window().unwrap();
        assert!(store.fill());
        assert!(store.adopt_fill());
        assert!(!store.adopt_fill());
        assert_eq!(
            store.apply(Event::HistoryError("refused".into())).unwrap(),
            [Event::HistoryError("refused".into())]
        );
        store
            .apply(Event::Reset {
                reason: "replaced".into(),
            })
            .unwrap();
        store.window().unwrap();
        assert!(!store.fill(), "a reset conversation has no earlier history");
    }

    #[test]
    fn chunked_output_pages_continue_without_losing_or_duplicating_bytes() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let text = "x".repeat(WINDOW_BYTES * 3);
        store
            .apply(Event::Item(history_item("large", &text)))
            .unwrap();
        let mut page = store.window().unwrap();
        while page.has_earlier {
            store.earlier().unwrap();
            page = store.window().unwrap();
        }
        let mut seen = std::collections::HashSet::new();
        let mut bytes = 0;
        loop {
            for item in &page.items {
                if seen.insert(item.id.clone())
                    && let ItemContent::Text { text, .. } = &item.content
                {
                    bytes += text.len();
                }
            }
            if !page.has_later {
                break;
            }
            let kept = page.items[page.items.len() / 2..].to_vec();
            let boundary = page.items.last().unwrap().id.clone();
            store.later().unwrap();
            page = store.window().unwrap();
            assert!(page.items.starts_with(&kept));
            assert_ne!(page.items.last().unwrap().id, boundary);
        }
        assert_eq!(bytes, text.len());
    }

    #[test]
    fn overlapping_history_inserts_prefix_middle_and_suffix_without_replacing_live_output() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for id in ["A", "C"] {
            store.apply(Event::Item(history_item(id, "live"))).unwrap();
        }
        store
            .apply(Event::History {
                items: ["prefix", "A", "B", "C", "D"]
                    .map(|id| history_item(id, "replay"))
                    .to_vec(),
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        assert_eq!(ids(&mut store), ["prefix", "A", "B", "C", "D"]);
        store
            .apply(Event::TextDelta {
                id: "C".into(),
                role: Role::Assistant,
                thinking: false,
                delta: " update".into(),
            })
            .unwrap();
        store
            .apply(Event::LatestHistory {
                items: ["B", "C", "D", "E"]
                    .map(|id| history_item(id, "stale"))
                    .to_vec(),
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        assert_eq!(ids(&mut store), ["prefix", "A", "B", "C", "D", "E"]);
        assert!(
            matches!(&store.window().unwrap().items[3].content, ItemContent::Text { text, .. } if text == "live update")
        );
    }

    #[test]
    fn local_notice_keeps_its_position_through_progress_and_history_refresh() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let prompt = history_item("prompt", "Start");
        let mut notice = history_item("codex-retry:test", "Reconnecting... 1/2");
        notice.role = Role::System;
        let answer = history_item("answer", "Recovered");
        for item in [prompt.clone(), notice, answer.clone()] {
            assert!(store.apply(Event::Item(item)).unwrap().is_empty());
        }
        store
            .apply(Event::LatestHistory {
                items: vec![prompt, answer],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        assert_eq!(ids(&mut store), ["prompt", "codex-retry:test", "answer"]);
        let snapshot = store.window().unwrap();
        assert_eq!(snapshot.items[1].role, Role::System);
        assert!(snapshot.items[1].at.is_some());
    }

    #[test]
    fn disjoint_latest_appends_and_disjoint_earlier_prepends() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for id in ["A", "B"] {
            store.apply(Event::Item(history_item(id, id))).unwrap();
        }
        store
            .apply(Event::LatestHistory {
                items: ["D", "E"].map(|id| history_item(id, id)).to_vec(),
                has_earlier: true,
                unfetched: None,
            })
            .unwrap();
        store
            .apply(Event::History {
                items: ["Y", "Z"].map(|id| history_item(id, id)).to_vec(),
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        assert_eq!(ids(&mut store), ["Y", "Z", "A", "B", "D", "E"]);
    }

    #[test]
    fn latest_history_does_not_satisfy_an_older_cursor_left_after_failure() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        // A full window slides to show an earlier page.
        store
            .apply(Event::History {
                items: rows(0, WINDOW_ITEMS),
                has_earlier: true,
                unfetched: None,
            })
            .unwrap();
        store.window().unwrap();
        assert_eq!(store.earlier().unwrap(), PageResult::AskProvider);
        assert!(store.pending_earlier.is_some());
        store
            .apply(Event::LatestHistory {
                items: vec![history_item("B", "B")],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        assert!(store.pending_earlier.is_none());
        assert!(!store.window().unwrap().has_later);
        let ids = ids(&mut store);
        assert_eq!(ids.len(), WINDOW_ITEMS);
        assert_eq!(ids[WINDOW_ITEMS - 2..], ["row-127", "B"]);
    }

    #[test]
    fn latest_history_response_preserves_newer_live_items_after_its_request_boundary() {
        for with_cached_items in [false, true] {
            let mut store = Store::at(std::env::temp_dir()).unwrap();
            if with_cached_items {
                store.apply(Event::Item(history_item("A", "A"))).unwrap();
                // Capture must include buffered text, not just flushed items.
                store
                    .apply(Event::TextDelta {
                        id: "B".into(),
                        role: Role::Assistant,
                        thinking: false,
                        delta: "B".into(),
                    })
                    .unwrap();
            }
            store.apply(Event::LatestHistoryStarted).unwrap();
            store.apply(Event::Item(history_item("F", "live"))).unwrap();
            store
                .apply(Event::LatestHistory {
                    items: ["D", "E"].map(|id| history_item(id, id)).to_vec(),
                    has_earlier: false,
                    unfetched: None,
                })
                .unwrap();
            assert_eq!(
                ids(&mut store),
                if with_cached_items {
                    vec!["A", "B", "D", "E", "F"]
                } else {
                    vec!["D", "E", "F"]
                }
            );
            assert!(store.latest_boundary.is_none());
        }
    }

    #[test]
    fn latest_history_boundary_survives_rebalance_and_keeps_the_held_page() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for id in ["A", "B"] {
            store.apply(Event::Item(history_item(id, id))).unwrap();
        }
        store
            .db
            .execute(
                "UPDATE items SET ordinal=CASE id WHEN 'A' THEN 1 ELSE 2 END",
                [],
            )
            .unwrap();
        store.end = Some((2, 0));
        store.apply(Event::LatestHistoryStarted).unwrap();
        store.apply(Event::Item(history_item("F", "live"))).unwrap();
        store
            .db
            .execute("UPDATE items SET ordinal=3 WHERE id='F'", [])
            .unwrap();
        store
            .apply(Event::LatestHistory {
                items: ["D", "E"].map(|id| history_item(id, id)).to_vec(),
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        assert_eq!(store.end, Some((2 * ORDINAL_STRIDE, 0)));
        assert_eq!(ids(&mut store), ["A"]);
        store.latest();
        assert_eq!(ids(&mut store), ["A", "B", "D", "E", "F"]);
    }

    #[test]
    fn latest_history_boundary_uses_the_predecessor_if_its_item_is_removed() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for id in ["A", "B"] {
            store.apply(Event::Item(history_item(id, id))).unwrap();
        }
        store.apply(Event::LatestHistoryStarted).unwrap();
        store.apply(Event::Item(history_item("F", "live"))).unwrap();
        store
            .apply(Event::ItemsRemoved {
                ids: vec!["B".into()],
            })
            .unwrap();
        store
            .apply(Event::LatestHistory {
                items: vec![history_item("D", "D")],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        assert_eq!(ids(&mut store), ["A", "D", "F"]);
    }

    #[test]
    fn latest_history_boundary_clears_on_failure_reset_and_exit() {
        for event in [
            Event::HistoryLoading(false),
            Event::Reset {
                reason: "reset".into(),
            },
            Event::Exited { code: None },
            Event::Error {
                message: "failed".into(),
                fatal: true,
            },
        ] {
            let mut store = Store::at(std::env::temp_dir()).unwrap();
            store.apply(Event::LatestHistoryStarted).unwrap();
            assert!(store.latest_boundary.is_some());
            store.apply(event).unwrap();
            assert!(store.latest_boundary.is_none());
        }
    }

    #[test]
    fn exhausted_ordinal_gap_rebalances_without_moving_chunk_cursors() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store
            .apply(Event::Item(history_item("A", &"x".repeat(3 * PART_BYTES))))
            .unwrap();
        store.apply(Event::Item(history_item("C", "live"))).unwrap();
        store
            .db
            .execute(
                "UPDATE items SET ordinal=CASE id WHEN 'A' THEN 1 ELSE 2 END",
                [],
            )
            .unwrap();
        store.end = Some((1, 2));
        store.first = Some((1, 0));
        store.pending_earlier = Some((2, 0));
        store
            .merge_history(
                vec![
                    history_item("A", "stale"),
                    history_item("B", "middle"),
                    history_item("C", "stale"),
                ],
                true,
                None,
                ItemOrigin::History,
            )
            .unwrap();
        assert_eq!(store.end, Some((ORDINAL_STRIDE, 2)));
        assert_eq!(store.first, Some((ORDINAL_STRIDE, 0)));
        assert_eq!(store.pending_earlier, Some((2 * ORDINAL_STRIDE, 0)));
        let page = store.window().unwrap();
        assert_eq!(page.items.len(), 2);
        assert!(page.has_later);
        assert_eq!(
            page.items
                .iter()
                .map(|item| item.content.byte_len())
                .sum::<usize>(),
            2 * PART_BYTES
        );
        store.latest();
        let page = store.window().unwrap();
        assert_eq!(page.items.last().unwrap().id, "C");
        assert_eq!(page.items[3].id, "B");
    }

    #[test]
    fn latest_or_failed_request_prevents_a_late_history_response_from_repinning() {
        let cancellations: [fn(&mut Store); 3] = [Store::latest, Store::history_failed, |store| {
            store.apply(Event::HistoryLoading(false)).unwrap();
        }];
        for cancel in cancellations {
            let mut store = Store::at(std::env::temp_dir()).unwrap();
            let text = |id: &str| Item {
                id: id.into(),
                role: Role::Assistant,
                content: ItemContent::Text {
                    text: id.into(),
                    thinking: false,
                    phase: Phase::Final,
                },
                started_at: None,
                at: None,
            };
            // A full window slides to show an earlier page.
            let mut items = rows(1, WINDOW_ITEMS);
            items.push(text("current"));
            store
                .apply(Event::History {
                    items,
                    has_earlier: true,
                    unfetched: None,
                })
                .unwrap();
            assert!(store.window().unwrap().has_earlier);
            assert_eq!(store.earlier().unwrap(), PageResult::AskProvider);
            assert!(store.pending_earlier.is_some());
            cancel(&mut store);
            assert!(store.pending_earlier.is_none());
            store
                .apply(Event::History {
                    items: vec![text("older")],
                    has_earlier: false,
                    unfetched: None,
                })
                .unwrap();
            let window = store.window().unwrap();
            assert!(!window.has_later);
            assert_eq!(window.items.last().unwrap().id, "current");
        }
    }

    #[test]
    fn oversized_unicode_item_pages_without_losing_bytes() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let original = "abcé🙂".repeat(600_000);
        store
            .apply(Event::Item(Item {
                id: "large".into(),
                role: Role::Assistant,
                content: ItemContent::Text {
                    text: original.clone(),
                    thinking: false,
                    phase: Phase::Final,
                },
                started_at: None,
                at: None,
            }))
            .unwrap();
        let mut pages = Vec::new();
        loop {
            let page = store.window().unwrap();
            let bytes: usize = page
                .items
                .iter()
                .map(|item| match &item.content {
                    ItemContent::Text { text, .. } => text.len(),
                    _ => panic!("unexpected content"),
                })
                .sum();
            assert!(bytes <= WINDOW_BYTES);
            pages.push(page.items);
            if !page.has_earlier {
                break;
            }
            assert_eq!(store.earlier().unwrap(), PageResult::Cached);
        }
        pages.reverse();
        let mut seen = std::collections::HashSet::new();
        let mut restored = String::new();
        for item in pages.into_iter().flatten() {
            if seen.insert(item.id.clone())
                && let ItemContent::Text { text, .. } = &item.content
            {
                restored.push_str(text);
            }
        }
        assert!(
            restored == original,
            "overlapping Unicode pages must reconstruct every original byte once"
        );
        store.latest();
        assert!(!store.window().unwrap().has_later);
    }
    #[test]
    fn delivery_round_trips_with_its_body_paged_like_prose() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let delivery = ItemContent::Delivery {
            kind: crate::chat::DeliveryKind::Report,
            from: "general-purpose".into(),
            sender: "a17925ac2cee519e2".into(),
            summary: String::new(),
            body: "## Findings\n".repeat(16),
        };
        store
            .apply(Event::Item(Item {
                id: "report".into(),
                role: Role::User,
                content: delivery.clone(),
                started_at: None,
                at: None,
            }))
            .unwrap();
        let window = store.window().unwrap();
        assert_eq!(window.items.len(), 1);
        assert_eq!(window.items[0].content, delivery);
    }

    /// A 2 MiB screenshot used to be rejected by the 64 KiB identity guard, which
    /// killed the provider and prevented the session from reopening.
    #[test]
    fn inline_image_far_past_the_identity_budget_round_trips() {
        use crate::chat::OpeningTitle;

        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store.apply(Event::OpeningHistoryComplete).unwrap();
        let payload = format!("data:image/png;base64,{}", "QUJD".repeat(512 * 1024));
        let events = store
            .apply(Event::Item(Item {
                id: "shot".into(),
                role: Role::User,
                content: ItemContent::Image {
                    path: payload,
                    description: "screenshot".into(),
                    reference: None,
                },
                started_at: None,
                at: None,
            }))
            .unwrap();
        assert_eq!(events, [Event::OpeningTitle(OpeningTitle::Image)]);
        let window = store.window().unwrap();
        assert_eq!(window.items.len(), 1);
        match &window.items[0].content {
            ItemContent::Image {
                path, description, ..
            } => {
                assert!(path.starts_with(store.directory().to_str().unwrap()));
                assert!(crate::chat::is_cached_inline_image(std::path::Path::new(
                    path
                )));
                assert_eq!(fs::read(path).unwrap(), b"ABC".repeat(512 * 1024));
                assert_eq!(description, "screenshot");
            }
            other => panic!("unexpected content {other:?}"),
        }
        // The session stays usable: later items still apply and page.
        store
            .apply(Event::Item(Item {
                id: "after".into(),
                role: Role::Assistant,
                content: ItemContent::Text {
                    text: "ok".into(),
                    thinking: false,
                    phase: Phase::Final,
                },
                started_at: None,
                at: None,
            }))
            .unwrap();
        assert_eq!(store.window().unwrap().items.len(), 2);
    }
    #[test]
    fn image_payloads_share_one_file_and_invalid_payloads_do_not_end_history() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for id in ["a", "b", "invalid"] {
            let warnings = store
                .apply(Event::Item(Item {
                    id: id.into(),
                    role: Role::Assistant,
                    started_at: None,
                    at: None,
                    content: ItemContent::Image {
                        path: if id == "invalid" {
                            "data:image/png;base64,%%%".into()
                        } else {
                            "data:image/png;base64,QUJD".into()
                        },
                        description: id.into(),
                        reference: None,
                    },
                }))
                .unwrap();
            assert_eq!(warnings.is_empty(), id != "invalid");
        }
        let window = store.window().unwrap();
        assert_eq!(window.items.len(), 3);
        let path = |index: usize| match &window.items[index].content {
            ItemContent::Image { path, .. } => path,
            _ => unreachable!(),
        };
        assert_eq!(path(0), path(1));
        assert!(path(2).is_empty());
        let image_path = PathBuf::from(path(0));
        assert_eq!(
            fs::metadata(&image_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(postcard::to_stdvec(&window.items).unwrap().len() < 1024);
        drop(store);
        assert!(!image_path.exists());
    }
    /// Unbounded identity metadata degrades presentation instead of ending the actor.
    #[test]
    fn oversized_identity_metadata_reports_without_failing() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let events = store
            .apply(Event::Item(Item {
                id: "call".into(),
                role: Role::Assistant,
                content: ItemContent::Tool {
                    name: "n".repeat(128 * 1024),
                    input: "{}".into(),
                    output: String::new(),
                    status: crate::chat::ToolStatus::Running,
                },
                started_at: None,
                at: None,
            }))
            .unwrap();
        assert!(
            matches!(events.as_slice(), [Event::Error { fatal: false, .. }]),
            "{events:?}"
        );
        let window = store.window().unwrap();
        assert_eq!(window.items.len(), 1);
        match &window.items[0].content {
            ItemContent::Tool { name, input, .. } => {
                assert!(name.len() <= NAME_BYTES);
                assert_eq!(input, "{}");
            }
            other => panic!("unexpected content {other:?}"),
        }
    }
    fn change_set(changes: Vec<crate::chat::FileChange>) -> Event {
        Event::Item(Item {
            id: "edit".into(),
            role: Role::Assistant,
            content: ItemContent::Changes {
                changes,
                status: crate::chat::ToolStatus::Succeeded,
            },
            started_at: None,
            at: None,
        })
    }
    fn change(path: &str, diff: String) -> crate::chat::FileChange {
        crate::chat::FileChange {
            lines: crate::chat::LineOrigin::File,
            path: path.into(),
            kind: crate::chat::ChangeKind::Updated,
            diff,
        }
    }
    /// Each part's changes, as `(path, patch)`.
    fn patches(store: &mut Store) -> Vec<Vec<(String, String)>> {
        store
            .window()
            .unwrap()
            .items
            .iter()
            .map(|item| match &item.content {
                ItemContent::Changes { changes, .. } => changes
                    .iter()
                    .map(|change| (change.path.clone(), change.diff.clone()))
                    .collect(),
                other => panic!("unexpected content {other:?}"),
            })
            .collect()
    }
    /// A write's patch is the whole file, so a patch is paged like any other
    /// body: one far past the identity budget comes back complete and without
    /// a warning, where it used to come back as its first 32 KiB.
    #[test]
    fn a_patch_past_the_identity_budget_round_trips() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let mut diff = String::from("@@ -0,0 +1,2500 @@\n");
        for line in 0..2500 {
            diff.push_str(&format!("+line {line} of a file λ the provider wrote\n"));
        }
        assert!(diff.len() > METADATA_LIMIT && diff.len() < PART_BYTES);
        let events = store
            .apply(change_set(vec![change("src/app.rs", diff.clone())]))
            .unwrap();
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(patches(&mut store), [[("src/app.rs".to_owned(), diff)]]);
        // A single line longer than the old bound is a line like any other.
        let line = format!(
            "@@ -1 +1 @@\n-{}\n+{}\n",
            "a".repeat(40_000),
            "b".repeat(40_000)
        );
        let events = store
            .apply(change_set(vec![change("min.js", line.clone())]))
            .unwrap();
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(patches(&mut store), [[("min.js".to_owned(), line)]]);
    }
    /// A change set larger than a part is shown in parts, each naming the
    /// files it holds lines of and starting where a line does: the first byte
    /// of a patch line says whether it was added or removed, so a part that
    /// began inside one would show an edit nobody made.
    #[test]
    fn a_change_set_pages_on_line_boundaries_without_losing_a_file() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let patch = |name: &str, lines: usize| {
            let mut diff = format!("@@ -1 +1,{lines} @@\n-gone from {name}\n");
            for line in 0..lines {
                diff.push_str(&format!("+line {line} of {name} → added\n"));
            }
            diff
        };
        let changes = vec![
            change("empty-first", String::new()),
            change("a.rs", patch("a.rs", 9000)),
            change("mode-only", String::new()),
            change("b.rs", patch("b.rs", 40)),
            change("c.rs", patch("c.rs", 7000)),
            change("empty-last", String::new()),
        ];
        let total: usize = changes.iter().map(|change| change.diff.len()).sum();
        assert!(total > 3 * PART_BYTES);
        let events = store.apply(change_set(changes.clone())).unwrap();
        assert!(events.is_empty(), "{events:?}");
        let parts = patches(&mut store);
        assert_eq!(parts.len(), total.div_ceil(PART_BYTES));
        let mut restored: Vec<(String, String)> = Vec::new();
        for part in &parts {
            for (path, diff) in part {
                assert!(
                    diff.is_empty() || diff.starts_with(['@', '+', '-']),
                    "a part of {path} starts inside a line: {:?}",
                    &diff[..diff.len().min(32)]
                );
                assert!(diff.is_empty() || diff.ends_with('\n'));
                match restored.last_mut() {
                    Some((last, whole)) if last == path => whole.push_str(diff),
                    _ => restored.push((path.clone(), diff.clone())),
                }
            }
        }
        assert_eq!(
            restored,
            changes
                .into_iter()
                .map(|change| (change.path, change.diff))
                .collect::<Vec<_>>()
        );
        // A part past the first is another item to the view, under an id
        // that says which lines it is.
        let window = store.window().unwrap();
        assert_eq!(window.items[0].id, "edit");
        assert!(
            window.items[1]
                .id
                .starts_with("edit:native-part:1:changes:")
        );
        // A result that replaces the patch replaces every part of it.
        store
            .apply(change_set(vec![change(
                "a.rs",
                "@@ -1 +1 @@\n-a\n+b\n".into(),
            )]))
            .unwrap();
        assert_eq!(
            patches(&mut store),
            [[("a.rs".to_owned(), "@@ -1 +1 @@\n-a\n+b\n".to_owned())]]
        );
    }
    /// What cannot be paged is the list of paths, so a change set naming more
    /// of them than fit keeps its first files, each with the whole of its own
    /// patch and none of a dropped file's.
    #[test]
    fn a_change_set_of_too_many_paths_keeps_its_first_files_whole() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let changes: Vec<_> = (0..200)
            .map(|index| {
                change(
                    &format!("{index:04}/{}", "p".repeat(NAME_BYTES - 5)),
                    format!("@@ -1 +1 @@\n-old {index}\n+new {index}\n"),
                )
            })
            .collect();
        let events = store.apply(change_set(changes.clone())).unwrap();
        assert!(
            matches!(events.as_slice(), [Event::Error { fatal: false, .. }]),
            "{events:?}"
        );
        let [kept] = &patches(&mut store)[..] else {
            panic!("the paths that fit are one part");
        };
        assert!(!kept.is_empty() && kept.len() < changes.len());
        for ((path, diff), change) in kept.iter().zip(&changes) {
            assert_eq!((path, diff), (&change.path, &change.diff));
        }
    }
    /// A finished command that printed `output`.
    fn command(id: &str, output: &str) -> Item {
        Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Command {
                label: "Run cargo".into(),
                command: "cargo test".into(),
                working_directory: "/repo".into(),
                action: crate::chat::CommandAction::Run,
                status: crate::chat::ToolStatus::Succeeded,
                exit_code: Some(0),
                duration_ms: Some(12),
                output: output.into(),
            },
            started_at: None,
            at: None,
        }
    }
    /// The serialized bytes a window would send, which is what its budget is
    /// for.
    fn window_bytes(window: &Window) -> usize {
        window
            .items
            .iter()
            .map(|item| postcard::to_stdvec(item.as_ref()).unwrap().len())
            .sum()
    }
    /// A numbered build log of `lines` lines, so that where an excerpt cut
    /// it can be checked line by line.
    fn build_log(prefix: &str, lines: usize) -> String {
        (0..lines)
            .map(|line| format!("{prefix} line {line:07}: compiling crate number {line}\n"))
            .collect()
    }

    /// A short output is shown whole, as before.
    #[test]
    fn short_command_output_is_one_row_shown_whole() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let output = build_log("short", 100);
        assert!(output.len() < EXCERPT_BYTES);
        store.apply(Event::Item(command("exec", &output))).unwrap();
        let window = store.window().unwrap();
        assert_eq!(window.items.len(), 1);
        assert!(matches!(
            &window.items[0].content,
            ItemContent::Command { output: shown, label, .. } if *shown == output && label == "Run cargo"
        ));
    }

    /// An output of exactly the excerpt size is shown whole; one byte more is
    /// excerpted.
    #[test]
    fn excerpting_starts_just_past_its_size() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let whole = "x".repeat(EXCERPT_BYTES - 1) + "\n";
        let over = whole.clone() + "y";
        store.apply(Event::Item(command("whole", &whole))).unwrap();
        store.apply(Event::Item(command("over", &over))).unwrap();
        let window = store.window().unwrap();
        let shown: Vec<&str> = window
            .items
            .iter()
            .map(|item| match &item.content {
                ItemContent::Command { output, .. } => output.as_str(),
                _ => panic!("commands stay commands"),
            })
            .collect();
        assert_eq!(shown[0], whole);
        assert!(!crate::chat::is_excerpt(shown[0]));
        assert!(crate::chat::is_excerpt(shown[1]));
        assert!(shown[1].len() < over.len());
    }

    /// Output with no line breaks is cut between whole characters, so the
    /// excerpt is still the output's own start and end.
    #[test]
    fn an_excerpt_of_one_long_line_cuts_between_characters() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        // Two- and three-byte characters, so no fixed offset is a boundary.
        let output = "\u{3bb}\u{2026}".repeat(30_000);
        store.apply(Event::Item(command("exec", &output))).unwrap();
        let window = store.window().unwrap();
        let ItemContent::Command { output: shown, .. } = &window.items[0].content else {
            panic!("the command is still a command");
        };
        assert!(crate::chat::is_excerpt(shown));
        let mut lines = shown.split('\n');
        let (head, gap, tail) = (
            lines.next().unwrap(),
            lines.next().unwrap(),
            lines.next().unwrap(),
        );
        assert_eq!(lines.next(), None);
        assert!(!head.is_empty() && !tail.is_empty());
        assert!(output.starts_with(head) && output.ends_with(tail));
        assert_eq!(
            format!("{gap}\n"),
            crate::chat::excerpt_gap((output.len() - head.len() - tail.len()) as u64)
        );
    }

    /// One enormous output is one row among the conversation around it,
    /// showing its first and last lines and how much was left out between
    /// them, while Copy still reads every byte.
    #[test]
    fn enormous_command_output_is_one_excerpted_row_beside_its_neighbours() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let output = build_log("build", 100_000);
        assert!(output.len() > 4 * 1024 * 1024);
        store
            .apply(Event::Item(history_item("before", "Let me run the tests.")))
            .unwrap();
        store.apply(Event::Item(command("exec", &output))).unwrap();
        store
            .apply(Event::Item(history_item("after", "They all pass.")))
            .unwrap();
        let window = store.window().unwrap();
        let ids: Vec<_> = window.items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["before", "exec", "after"]);
        assert!(!window.has_earlier && !window.has_later);
        let ItemContent::Command {
            label,
            output: shown,
            ..
        } = &window.items[1].content
        else {
            panic!("the command is still a command");
        };
        assert_eq!(label, "Run cargo");
        assert!(shown.len() < EXCERPT_BYTES, "{}", shown.len());
        let lines: Vec<&str> = shown.lines().collect();
        let gap = lines
            .iter()
            .position(|line| line.ends_with(" not shown \u{22ef}"))
            .expect("the excerpt says what it left out");
        // Head and tail are whole lines of the output, in order.
        assert_eq!(lines[0], output.lines().next().unwrap());
        assert_eq!(lines.last(), output.lines().last().as_ref());
        let head = lines[..gap].join("\n") + "\n";
        let tail = lines[gap + 1..].join("\n") + "\n";
        assert!(output.starts_with(&head));
        assert!(output.ends_with(&tail));
        assert!(tail.len() > head.len(), "the end is the larger share");
        let omitted = output.len() - head.len() - tail.len();
        assert_eq!(
            format!("{}\n", lines[gap]),
            crate::chat::excerpt_gap(omitted as u64)
        );
        assert!(crate::chat::is_excerpt(shown));
        let source = store.copy_projection[1]
            .clone()
            .expect("output copy source");
        assert_eq!(source.bytes as usize, output.len());
        let mut copied = String::new();
        loop {
            let page = store.text_copy(&source, copied.len() as u64).unwrap();
            copied.push_str(&page.text);
            if page.done {
                break;
            }
        }
        assert_eq!(copied, output);
    }

    /// A tool's input and output are excerpted each on its own, and Copy of
    /// its output reads the output, not the input.
    #[test]
    fn enormous_tool_input_and_output_are_excerpted_separately() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let input = build_log("input", 3_000);
        let output = build_log("output", 30_000);
        assert!(input.len() > EXCERPT_BYTES && output.len() > EXCERPT_BYTES);
        store
            .apply(Event::Item(Item {
                id: "call".into(),
                role: Role::Assistant,
                content: ItemContent::Tool {
                    name: "shell".into(),
                    input: input.clone(),
                    output: output.clone(),
                    status: crate::chat::ToolStatus::Succeeded,
                },
                started_at: None,
                at: None,
            }))
            .unwrap();
        let window = store.window().unwrap();
        assert_eq!(window.items.len(), 1);
        let ItemContent::Tool {
            name,
            input: shown_input,
            output: shown_output,
            ..
        } = &window.items[0].content
        else {
            panic!("the tool is still a tool");
        };
        assert_eq!(name, "shell");
        for (shown, whole) in [(shown_input, &input), (shown_output, &output)] {
            assert!(shown.len() < EXCERPT_BYTES);
            assert!(whole.starts_with(shown.lines().next().unwrap()));
            assert!(whole.ends_with(&format!("{}\n", shown.lines().last().unwrap())));
        }
        let source = store.copy_projection[0].clone().unwrap();
        assert_eq!(source.bytes as usize, output.len());
        assert_eq!(
            store.text_copy(&source, 0).unwrap().text,
            output[..crate::chat::TEXT_COPY_PAGE_BYTES]
        );
    }

    /// A message opened by an item and extended by deltas, as ACP streams it,
    /// keeps one copy source that covers every chunk.
    #[test]
    fn an_item_extended_by_deltas_copies_whole() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store
            .apply(Event::Item(Item {
                id: "acp-message:1".into(),
                role: Role::Assistant,
                content: ItemContent::Text {
                    text: "Hello".into(),
                    thinking: false,
                    phase: crate::chat::Phase::Final,
                },
                started_at: None,
                at: None,
            }))
            .unwrap();
        store
            .apply(Event::TextDelta {
                id: "acp-message:1".into(),
                role: Role::Assistant,
                thinking: false,
                delta: ", world".into(),
            })
            .unwrap();
        store.window().unwrap();
        let source = store.copy_projection[0].clone().expect("copyable");
        assert_eq!(source.bytes, 12);
        assert_eq!(store.text_copy(&source, 0).unwrap().text, "Hello, world");
    }

    /// Output streaming past the excerpt size keeps one row with the same ID,
    /// so a reader who opened it keeps it open, and its copy source grows with
    /// it rather than being replaced.
    #[test]
    fn streamed_output_keeps_one_row_and_its_copy_source_grows() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let mut running = command("exec", "");
        if let ItemContent::Command { status, .. } = &mut running.content {
            *status = crate::chat::ToolStatus::Running;
        }
        store.apply(Event::Item(running)).unwrap();
        let first = store.copy_parent_source("exec").unwrap().unwrap();
        let mut output = String::new();
        for chunk in 0..60 {
            let delta = build_log(&format!("chunk {chunk}"), 100);
            store
                .apply(Event::OutputDelta {
                    id: "exec".into(),
                    offset: output.len(),
                    delta: delta.clone(),
                })
                .unwrap();
            output.push_str(&delta);
        }
        assert!(output.len() > 4 * EXCERPT_BYTES);
        let window = store.window().unwrap();
        assert_eq!(window.items.len(), 1);
        assert_eq!(window.items[0].id, "exec");
        let ItemContent::Command { output: shown, .. } = &window.items[0].content else {
            panic!("the command is still a command");
        };
        assert!(shown.ends_with(&output[output.len() - 1000..]));
        let source = store.copy_projection[0].clone().unwrap();
        assert_eq!(
            (source.token, source.revision),
            (first.token, first.revision),
            "an append keeps the source"
        );
        assert_eq!(source.bytes as usize, output.len());
    }

    /// A step's copy source follows the field its output is kept in. A
    /// rewrite that extends what it copied keeps the source, as an append
    /// does, even when the step changes kind; one that changes those bytes
    /// replaces it, so a pending copy cannot mix the two.
    #[test]
    fn a_step_copy_source_survives_only_a_rewrite_that_extends_it() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let output = build_log("tool", 2_000);
        store
            .apply(Event::Item(Item {
                id: "step".into(),
                role: Role::Assistant,
                content: ItemContent::Tool {
                    name: "shell".into(),
                    input: "cargo test".into(),
                    output: output.clone(),
                    status: crate::chat::ToolStatus::Running,
                },
                started_at: None,
                at: None,
            }))
            .unwrap();
        let tool = store.copy_parent_source("step").unwrap().unwrap();
        assert_eq!(tool.bytes as usize, output.len());
        let extended = output.clone() + &build_log("command", 2_000);
        store
            .apply(Event::Item(command("step", &extended)))
            .unwrap();
        let kept = store.copy_parent_source("step").unwrap().unwrap();
        assert_eq!((kept.token, kept.revision), (tool.token, tool.revision));
        assert_eq!(kept.bytes as usize, extended.len());
        let rewritten = build_log("final", 4_000);
        store
            .apply(Event::Item(command("step", &rewritten)))
            .unwrap();
        let replaced = store.copy_parent_source("step").unwrap().unwrap();
        assert_ne!(
            (replaced.token, replaced.revision),
            (kept.token, kept.revision)
        );
        assert_eq!(replaced.bytes as usize, rewritten.len());
        let mut copied = String::new();
        loop {
            let page = store.text_copy(&replaced, copied.len() as u64).unwrap();
            copied.push_str(&page.text);
            if page.done {
                break;
            }
        }
        assert_eq!(copied, rewritten);
    }

    /// Paging through history holding several enormous outputs keeps whole
    /// windows of conversation in both directions: each output costs a row,
    /// not the window.
    #[test]
    fn paging_through_enormous_outputs_keeps_the_conversation_around_them() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        // Each output is larger than a part, which is what used to split it.
        let output = build_log("build", 6_000);
        assert!(output.len() > 2 * PART_BYTES);
        let mut expected = Vec::new();
        for turn in 0..50 {
            for (id, item) in [
                (
                    format!("{turn:03}-ask"),
                    history_item(&format!("{turn:03}-ask"), "Run it again."),
                ),
                (
                    format!("{turn:03}-run"),
                    command(&format!("{turn:03}-run"), &output),
                ),
                (
                    format!("{turn:03}-answer"),
                    history_item(&format!("{turn:03}-answer"), "Done."),
                ),
            ] {
                store.apply(Event::Item(item)).unwrap();
                expected.push(id);
            }
        }
        let whole = |page: &Window| {
            assert!(window_bytes(page) <= WINDOW_BYTES);
            assert!(page.items.len() > 3, "{}", page.items.len());
            assert!(
                page.items
                    .iter()
                    .all(|item| crate::chat::TranscriptPart::parse(&item.id).is_none()),
                "no output is cut into parts"
            );
        };
        let mut page = store.window().unwrap();
        whole(&page);
        // The item count bounds the latest window, not one output's bytes.
        assert_eq!(page.items.len(), WINDOW_ITEMS);
        let mut seen: std::collections::BTreeSet<String> =
            page.items.iter().map(|item| item.id.clone()).collect();
        let mut pages = 0;
        while page.has_earlier {
            let oldest = page.items[0].id.clone();
            store.earlier().unwrap();
            page = store.window().unwrap();
            assert!(page.items[0].id < oldest, "paging back made progress");
            whole(&page);
            seen.extend(page.items.iter().map(|item| item.id.clone()));
            pages += 1;
            assert!(pages < 20, "paging back never reached the start");
        }
        assert_eq!(page.items[0].id, expected[0]);
        assert_eq!(seen.len(), expected.len(), "every row was shown");
        while page.has_later {
            let newest = page.items.last().unwrap().id.clone();
            store.later().unwrap();
            page = store.window().unwrap();
            assert!(
                page.items.last().unwrap().id > newest,
                "paging on made progress"
            );
            whole(&page);
            pages += 1;
            assert!(pages < 40, "paging on never reached the end");
        }
        assert_eq!(&page.items.last().unwrap().id, expected.last().unwrap());
    }

    /// A part id is the key the view's disclosure state is held under, and a
    /// provider rewrites a live item. A part that kept its old id would open
    /// on its first paint because the reader had expanded what that id used
    /// to name, so the id names the item's layout as well as its bytes.
    #[test]
    fn re_sliced_parts_do_not_reuse_the_ids_of_different_bytes() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let body = "report line\n".repeat(30_000);
        assert!(body.len() > 2 * PART_BYTES);
        let parts = |window: Window| {
            window
                .items
                .into_iter()
                .map(|item| item.id.clone())
                .filter(|id| id.contains(":native-part:"))
                .collect::<Vec<_>>()
        };
        store
            .apply(Event::Item(history_item("report", &body)))
            .unwrap();
        let before = parts(store.window().unwrap());
        assert!(before.len() > 1, "{before:?}");
        // Nothing changed between the two windows, so every part keeps its id
        // and a reader who expands one and scrolls does not lose it.
        assert_eq!(parts(store.window().unwrap()), before);
        store
            .apply(Event::Item(Item {
                id: "report".into(),
                role: Role::Assistant,
                content: ItemContent::Delivery {
                    kind: crate::chat::DeliveryKind::Report,
                    from: "reviewer".into(),
                    sender: String::new(),
                    summary: String::new(),
                    body,
                },
                started_at: None,
                at: None,
            }))
            .unwrap();
        let after = parts(store.window().unwrap());
        assert!(after.len() > 1, "{after:?}");
        for id in &after {
            assert!(
                !before.contains(id),
                "part id {id} was reused for different bytes"
            );
        }
    }
    #[test]
    fn replayed_items_acquire_a_stable_start_on_the_first_live_delta() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let text = Item {
            id: "text".into(),
            role: Role::Assistant,
            content: ItemContent::Text {
                text: String::new(),
                thinking: true,
                phase: Phase::Final,
            },
            started_at: None,
            at: None,
        };
        let tool = Item {
            id: "tool".into(),
            role: Role::Assistant,
            content: ItemContent::Tool {
                name: "exec".into(),
                input: "run".into(),
                output: String::new(),
                status: crate::chat::ToolStatus::Running,
            },
            started_at: None,
            at: None,
        };
        store
            .apply(Event::History {
                items: vec![text, tool],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        assert!(
            store
                .window()
                .unwrap()
                .items
                .iter()
                .all(|item| item.started_at.is_none())
        );
        let mut initial_starts = Vec::new();
        for offset in 0..2 {
            store
                .apply(Event::TextDelta {
                    id: "text".into(),
                    role: Role::Assistant,
                    thinking: true,
                    delta: "x".into(),
                })
                .unwrap();
            store
                .apply(Event::OutputDelta {
                    id: "tool".into(),
                    offset,
                    delta: "x".into(),
                })
                .unwrap();
            let first = store.window().unwrap().items;
            let starts: Vec<_> = first.iter().map(|item| item.started_at.unwrap()).collect();
            if offset == 0 {
                initial_starts = starts.clone();
            } else {
                assert_eq!(starts, initial_starts);
            }
            // A same-ID replay must not replace the timing acquired by live work.
            store
                .apply(Event::History {
                    items: first
                        .iter()
                        .map(|item| {
                            let mut replay = (**item).clone();
                            replay.started_at = None;
                            replay.at = None;
                            replay
                        })
                        .collect(),
                    has_earlier: false,
                    unfetched: None,
                })
                .unwrap();
            let replayed = store.window().unwrap().items;
            assert_eq!(
                replayed
                    .iter()
                    .map(|item| item.started_at.unwrap())
                    .collect::<Vec<_>>(),
                starts
            );
            if offset == 0 {
                // Set last observations apart from the starts deterministically;
                // the next delta must preserve the first start, not this later stamp.
                for item in first {
                    let mut updated = (*item).clone();
                    updated.at = Some(updated.started_at.unwrap() + 1_000);
                    let metadata = postcard::to_stdvec(&updated).unwrap();
                    store
                        .db
                        .execute(
                            "UPDATE items SET metadata=?2 WHERE id=?1",
                            params![updated.id, metadata],
                        )
                        .unwrap();
                }
            }
        }
        let items = store.window().unwrap().items;
        for item in items {
            assert!(item.started_at.is_some());
        }
    }

    #[test]
    fn tool_start_survives_output_deltas_and_completion_replacement() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let tool = |status| Item {
            id: "tool".into(),
            role: Role::Assistant,
            content: ItemContent::Tool {
                name: "exec".into(),
                input: "run".into(),
                output: String::new(),
                status,
            },
            started_at: None,
            at: None,
        };
        store
            .apply(Event::Item(tool(crate::chat::ToolStatus::Running)))
            .unwrap();
        let started = store.window().unwrap().items[0].started_at.unwrap();
        store
            .apply(Event::OutputDelta {
                id: "tool".into(),
                offset: 0,
                delta: "working".into(),
            })
            .unwrap();
        let streaming = store.window().unwrap().items[0].clone();
        assert_eq!(streaming.started_at, Some(started));
        assert!(streaming.at.unwrap() >= started);
        store
            .apply(Event::Item(tool(crate::chat::ToolStatus::Succeeded)))
            .unwrap();
        let completed = store.window().unwrap().items[0].clone();
        assert_eq!(completed.started_at, Some(started));
        assert!(completed.at.unwrap() >= streaming.at.unwrap());
    }

    #[test]
    fn a_scoped_tool_settlement_preserves_the_existing_body() {
        use crate::chat::{CommandAction, Snapshot, ToolStatus};

        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let mut snapshot = Snapshot::default();
        let command = Item {
            id: "step".into(),
            role: Role::Assistant,
            started_at: None,
            at: None,
            content: ItemContent::Command {
                command: "cargo test".into(),
                label: "Run tests".into(),
                working_directory: "/project".into(),
                action: CommandAction::Run,
                status: ToolStatus::Running,
                exit_code: None,
                duration_ms: None,
                output: "compiling".into(),
            },
        };
        for event in [
            Event::Item(command.clone()),
            Event::SubagentItem {
                id: "worker".into(),
                item: command,
            },
            Event::ToolSettlement {
                parent: Some("worker".into()),
                id: "step".into(),
                status: ToolStatus::Failed,
                exit_code: Some(7),
                detail: Some(ToolSettlementDetail::Output("tests failed".into())),
            },
            Event::ToolSettlement {
                parent: None,
                id: "step".into(),
                status: ToolStatus::Running,
                exit_code: None,
                detail: Some(ToolSettlementDetail::Output("still compiling".into())),
            },
            Event::ToolSettlement {
                parent: None,
                id: "step".into(),
                status: ToolStatus::Stopped,
                exit_code: None,
                detail: None,
            },
        ] {
            let projected = store.apply(event).unwrap();
            crate::chat::runtime::project_events_for_test(&mut snapshot, projected);
        }
        let parent = store.window().unwrap();
        for (item, status, exit_code, text) in [
            (
                &parent.items[0],
                ToolStatus::Stopped,
                None,
                "still compiling",
            ),
            (
                &snapshot.subagents[0].items[0],
                ToolStatus::Failed,
                Some(7),
                "tests failed",
            ),
        ] {
            assert!(matches!(
                &item.content,
                ItemContent::Command { command, output, status: found, exit_code: code, .. }
                    if command == "cargo test" && output == text
                        && *found == status && *code == exit_code
            ));
        }

        let projected = store
            .apply(Event::ToolSettlement {
                parent: Some("worker".into()),
                id: "step".into(),
                status: ToolStatus::Succeeded,
                exit_code: Some(0),
                detail: Some(ToolSettlementDetail::Output("x".repeat(64 * 1024 + 1))),
            })
            .unwrap();
        crate::chat::runtime::project_events_for_test(&mut snapshot, projected);
        assert!(matches!(
            snapshot.subagents[0].items[0].content,
            ItemContent::Text { .. }
        ));
    }

    #[test]
    fn steps_left_running_at_exit_are_stopped_with_their_output_kept() {
        use crate::chat::ToolStatus;
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let tool = |id: &str, status| Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Tool {
                name: "Bash".into(),
                input: "sleep 6001".into(),
                output: String::new(),
                status,
            },
            started_at: None,
            at: None,
        };
        store
            .apply(Event::Item(tool("running", ToolStatus::Running)))
            .unwrap();
        store
            .apply(Event::OutputDelta {
                id: "running".into(),
                offset: 0,
                delta: "epoch 1 of 40".into(),
            })
            .unwrap();
        store
            .apply(Event::Item(tool("done", ToolStatus::Succeeded)))
            .unwrap();
        store
            .apply(Event::Item(tool("waiting", ToolStatus::Waiting)))
            .unwrap();
        // The actor reuses its last window, so the stop must reach it as a
        // change, not only in a fresh read.
        let mut presented = store.window().unwrap().items;
        let (started, streamed) = (presented[0].started_at, presented[0].at);
        store.stop_running_steps().unwrap();
        let items = store.window_reusing(&mut presented).unwrap().items;
        // The step ended when its provider did, not at its last output.
        assert_eq!(items[0].started_at, started);
        assert!(items[0].at >= streamed && items[0].at.is_some());
        let steps: Vec<_> = items
            .iter()
            .map(|item| match &item.content {
                ItemContent::Tool { output, status, .. } => (output.as_str(), *status),
                other => panic!("unexpected item {other:?}"),
            })
            .collect();
        assert_eq!(
            steps,
            [
                ("epoch 1 of 40", ToolStatus::Stopped),
                ("", ToolStatus::Succeeded),
                ("", ToolStatus::Stopped)
            ]
        );
        // Nothing is left to stop the second time.
        store.dirty = false;
        store.stop_running_steps().unwrap();
        assert!(!store.dirty);
    }

    /// The stamp is read as the moment an item finished, and a running daemon
    /// reaches its transcript through this cache, so the stamp has to survive
    /// caching, streaming and paging back out.
    #[test]
    fn cached_items_are_stamped_and_replayed_history_is_not() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let text = |id: &str, text: &str| Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Text {
                text: text.into(),
                thinking: false,
                phase: Phase::Final,
            },
            started_at: None,
            at: None,
        };
        store.apply(Event::Item(text("live", "first"))).unwrap();
        let created = store.window().unwrap().items[0]
            .at
            .expect("a cached observation carries a stamp");
        assert_eq!(store.window().unwrap().items[0].started_at, Some(created));
        store
            .apply(Event::TextDelta {
                id: "live".into(),
                role: Role::Assistant,
                thinking: false,
                delta: " more".into(),
            })
            .unwrap();
        let streamed = store.window().unwrap().items[0]
            .at
            .expect("accumulating a delta keeps the item stamped");
        assert!(streamed >= created);
        assert_eq!(store.window().unwrap().items[0].started_at, Some(created));
        store
            .apply(Event::History {
                items: vec![text("older", "replay")],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        let items = store.window().unwrap().items;
        assert_eq!(items[0].at, None);
        assert_eq!(items[0].started_at, None);
        assert_eq!(items[1].at, Some(streamed));
        assert_eq!(items[1].started_at, Some(created));
    }

    #[test]
    fn recovered_history_classifies_only_an_exact_completed_fallback_once() {
        let mut store = Store::new().unwrap();
        let generic = Item {
            id: "edit".into(),
            role: Role::Assistant,
            started_at: None,
            at: None,
            content: ItemContent::Tool {
                name: "Tool".into(),
                input: String::new(),
                output: "done".into(),
                status: crate::chat::ToolStatus::Succeeded,
            },
        };
        store.apply(Event::Item(generic)).unwrap();
        let original = store.window().unwrap().items[0].clone();
        let ordinal = store.ordinal("edit").unwrap();
        let recovered = Item {
            id: "edit".into(),
            role: Role::Assistant,
            started_at: None,
            at: None,
            content: ItemContent::Changes {
                changes: vec![change("a.rs", "@@ -1 +1 @@\n-old\n+new\n".into())],
                status: crate::chat::ToolStatus::Succeeded,
            },
        };
        store
            .apply(Event::History {
                items: vec![recovered.clone()],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        let mut snapshot = crate::chat::Snapshot::default();
        store.publish_files(&mut snapshot).unwrap();
        assert_eq!(snapshot.file_changes.applied_files, 1);
        assert_eq!(snapshot.file_changes.files[0].succeeded, 1);
        let revision = snapshot.file_changes.revision;
        let upgraded = store.window().unwrap().items[0].clone();
        assert!(matches!(&upgraded.content, ItemContent::Changes { .. }));
        assert_eq!(upgraded.at, original.at);
        assert_eq!(upgraded.started_at, original.started_at);
        assert_eq!(store.ordinal("edit").unwrap(), ordinal);
        store
            .apply(Event::History {
                items: vec![recovered],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        store.publish_files(&mut snapshot).unwrap();
        assert_eq!(snapshot.file_changes.revision, revision);
        assert_eq!(snapshot.file_changes.files[0].succeeded, 1);
    }
    #[test]
    fn recovered_history_cannot_replace_known_tools_roles_or_different_outcomes() {
        use crate::chat::ToolStatus;
        for (name, input, status, role, recovered_status) in [
            (
                "Tool",
                "",
                ToolStatus::Succeeded,
                Role::Assistant,
                ToolStatus::Failed,
            ),
            (
                "Bash",
                "",
                ToolStatus::Succeeded,
                Role::Assistant,
                ToolStatus::Succeeded,
            ),
            (
                "Tool",
                "{}",
                ToolStatus::Succeeded,
                Role::Assistant,
                ToolStatus::Succeeded,
            ),
            (
                "Tool",
                "",
                ToolStatus::Running,
                Role::Assistant,
                ToolStatus::Running,
            ),
            (
                "Tool",
                "",
                ToolStatus::Succeeded,
                Role::User,
                ToolStatus::Succeeded,
            ),
        ] {
            let mut store = Store::new().unwrap();
            let original = Item {
                id: "edit".into(),
                role,
                started_at: None,
                at: None,
                content: ItemContent::Tool {
                    name: name.into(),
                    input: input.into(),
                    output: "original result".into(),
                    status,
                },
            };
            store.apply(Event::Item(original)).unwrap();
            let before = store.window().unwrap().items[0].clone();
            let recovered = Item {
                id: "edit".into(),
                role: Role::Assistant,
                started_at: None,
                at: None,
                content: ItemContent::Changes {
                    changes: vec![change("wrong.rs", "@@ -1 +1 @@\n-old\n+new\n".into())],
                    status: recovered_status,
                },
            };
            store
                .apply(Event::History {
                    items: vec![recovered],
                    has_earlier: false,
                    unfetched: None,
                })
                .unwrap();
            let after = store.window().unwrap().items[0].clone();
            assert_eq!(after, before);
            let mut snapshot = crate::chat::Snapshot::default();
            store.publish_files(&mut snapshot).unwrap();
            assert_eq!(snapshot.file_changes.total_files, 0);
        }
        let mut store = Store::new().unwrap();
        store
            .apply(change_set(vec![change(
                "known.rs",
                "@@ -1 +1 @@\n-old\n+new\n".into(),
            )]))
            .unwrap();
        let original = store.window().unwrap().items[0].as_ref().clone();
        let mut replacement = original.clone();
        if let ItemContent::Changes { changes, .. } = &mut replacement.content {
            changes[0].path = "wrong.rs".into();
        }
        store
            .apply(Event::History {
                items: vec![replacement],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        assert_eq!(store.window().unwrap().items[0].as_ref(), &original);
    }
}
