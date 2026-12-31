//! Private, disk-backed transcript. Stable provider IDs and byte-addressed chunks
//! keep both long conversations and a single enormous message pageable, and
//! let one enormous tool result be shown as an excerpt and copied whole.
mod asked;
mod edits;
mod file_changes;
mod find;
mod gathering;
#[cfg(test)]
pub(crate) mod history_test;
pub(super) mod saved;
mod text_copy;
mod unread;
use super::observed_at;
use crate::chat::{
    Command, CommandAction, DeliveryKind, Event, Item, ItemContent, Phase, Role,
    ToolSettlementDetail, ToolStatus,
};
use crate::digest::sha256_hex;
use base64::Engine as _;
pub(super) use gathering::SharedCache;
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
};
pub use unread::Unread;

/// How soon a reader who asked the provider for an earlier page asks again
/// when they are passing through it rather than reading it.
const ASKS_AGAIN: std::time::Duration = std::time::Duration::from_secs(2);
/// How long pages are read on for such a reader, unless they ask again.
const READ_AHEAD: std::time::Duration = std::time::Duration::from_secs(1);
/// How long pages wait once the window a reader moved to was built. A page
/// moves every index, so a reader whose index was already behind needs the
/// ones they are shown to hold until they have asked again.
const SEEK_SETTLES: std::time::Duration = std::time::Duration::from_millis(250);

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
/// The heap page cache, which holds the pages that gathered changes touched
/// until they are committed or their room is needed. Writes fill the cache to
/// this size and it stays full until the turn finishes; long text is read
/// straight from overflow pages and barely uses it. The bundled SQLite manages
/// memory, so every connection in the process shares one cache whose limit is
/// the sum of the open connections' sizes.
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

/// The items among `items` that can tell who stopped a turn: the markers of
/// stopped turns, and the prompts that explain one.
fn stop_evidence(items: &[Item]) -> Vec<String> {
    items
        .iter()
        .filter(|item| {
            crate::chat::is_stopped_notice(&item.content)
                || crate::chat::stop_explained_by(item).is_some()
        })
        .map(|item| item.id.clone())
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ItemOrigin {
    /// The daemon saw the provider report it, `at` this moment.
    Live {
        at: Option<u64>,
    },
    History,
    RecoveredTail {
        settles_tools: bool,
    },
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
    Output { field: i64, offset: usize },
}

/// What a streaming row still lacks in the database. Each write costs several
/// pages, and a provider streams a row in fragments of a few bytes, so they
/// wait here for a reader, or for an event that is not another fragment. The
/// cache dies with this process, so a crash loses nothing by it.
enum Pending {
    Append(PendingAppend),
    Row(PendingRow),
}

/// A row given whole with every fragment, each replacing the one before.
struct PendingRow {
    item: Item,
    /// When the daemon saw its latest fragment.
    at: Option<u64>,
}

/// Whether `item` is a call the provider may still be writing, all of which
/// its next fragment repeats. Nothing in it depends on the fragment before:
/// a [`ItemContent::Tool`] without input would keep the input of the one it
/// replaces.
fn repeats_whole(item: &Item) -> bool {
    match &item.content {
        ItemContent::Command { output, status, .. } => {
            *status == ToolStatus::Running && output.is_empty()
        }
        ItemContent::Changes { changes, status } => {
            *status == ToolStatus::Running && changes.is_empty()
        }
        _ => false,
    }
}

struct PendingAppend {
    id: String,
    kind: AppendKind,
    body: String,
    /// When the daemon saw its first fragment, and its latest.
    began: Option<u64>,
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
                (
                    AppendKind::Output { field, offset },
                    AppendKind::Output {
                        field: next_field,
                        offset: next_offset,
                    },
                ) => field == next_field && offset + self.body.len() == next_offset,
                _ => false,
            }
    }
}

struct ItemWrite {
    id: String,
    replaced_id: Option<String>,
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
    /// Whether it can hold no more, however much history there is.
    full: bool,
}

/// How much of the conversation a window holds.
#[derive(Clone, Copy)]
struct Extent {
    rows: usize,
    /// The most a window of its kind can hold.
    most: usize,
    bytes: usize,
}
impl Extent {
    /// What the window readers share holds.
    const SHARED: Self = Self {
        rows: WINDOW_ITEMS,
        most: WINDOW_ITEMS,
        bytes: WINDOW_BYTES,
    };
}

/// Where a window of one reader's own is read from.
#[derive(Clone, Copy)]
enum Place {
    /// Back from the conversation's end.
    Newest,
    /// Back from right before a row.
    Before(Cursor),
    /// On from a row.
    From(Cursor),
}

/// The most rows and bytes a window of one reader's own holds. A reply
/// carries one whole, along with the rest of the conversation's state.
const OWN_WINDOW_ITEMS: usize = 1024;
const OWN_WINDOW_BYTES: usize = 4 * 1024 * 1024;

struct PresentedCursor {
    cursor: Cursor,
    size: usize,
    parts: usize,
    metadata_len: usize,
    metadata_hash: u64,
    /// Set only when `cursor.1 > 0` so the reuse fast path verifies the owning
    /// item ID even for multi-part rows whose `Item::id` is a `TranscriptPart`.
    owner_id: Option<String>,
}

fn metadata_fingerprint(metadata: &[u8]) -> (usize, u64) {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET;
    for &byte in metadata {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    (metadata.len(), hash)
}

/// Everything about the window readers share that building one reads or
/// changes. A window built for one reader sets all of it aside, so a field
/// of [`Store`] that a build uses belongs here too.
struct SharedWindow {
    dirty: bool,
    end: Option<Cursor>,
    first: Option<Cursor>,
    newest: Option<Cursor>,
    reaches_end: bool,
    middle: Option<Cursor>,
    forward: Option<Cursor>,
    slide: Option<Slide>,
    paging: bool,
    seeking: bool,
    reading: Reading,
    cached_earlier: bool,
    room: bool,
    window_rank: HistoryRank,
    changed: Option<HashSet<String>>,
    copy_projection: Vec<Option<crate::chat::TextCopySource>>,
    presented_cursors: Vec<PresentedCursor>,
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
    /// It takes far more reading than a page, which is only done for someone
    /// who asks for it.
    PutOff,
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
    shared: SharedCache,
    /// Whether changes are gathered in one transaction, as [`gathering`]
    /// says, rather than each committed by itself.
    gathers: bool,
    /// That transaction is open.
    gathered: bool,
    /// It is one of [`Self::by_itself`].
    by_itself: bool,
    pub(super) diagnostics: super::child_diagnostics::Backing,
    copy_cache: uuid::Uuid,
    copy_revision: u64,
    copy_projection: Vec<Option<crate::chat::TextCopySource>>,
    presented_cursors: Vec<PresentedCursor>,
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
    /// Until when the provider's earlier pages are read one after another,
    /// for a search or for a reader on the way back.
    read_on_until: Option<std::time::Instant>,
    /// A reader moved the window to an item, and it has not been built since.
    seeking: bool,
    /// Until when the window last built for such a reader keeps its place in
    /// the conversation ([`SEEK_SETTLES`]).
    settles_until: Option<std::time::Instant>,
    /// When a reader last came to the oldest cached item.
    asked_provider: Option<std::time::Instant>,
    /// Whether the provider answers a request for a page later, as Codex
    /// does, rather than at once, as Claude's saved file does. The window
    /// holds much back while a page is on its way, so those are asked for one
    /// at a time, each once a reader was shown the last. A Claude chat opened
    /// on its end is read whole for its first page, and has the others at hand.
    answers_later: bool,
    /// Whether a page the provider answers later is on its way.
    page_awaited: bool,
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
    /// A reader's own window ([`Store::own_into`]) ran out of cached history,
    /// and no page was asked for since.
    own_short: bool,
    latest_boundary: Option<LatestBoundary>,
    /// The end of the opening history page, even if that row is retracted.
    opening_history_end: Option<(String, i64)>,
    pub dirty: bool,
    /// Dirty identities are bounded even while the conversation is hidden.
    changed: Option<std::collections::HashSet<String>>,
    /// What changed since a reader last read a window of its own.
    edits: edits::Edits,
    /// What changed since the conversation's follower last read it.
    following: unread::Following,
    /// How many reads a follower in another process has had once it receives
    /// the last one; see [`Self::unread_after`].
    unread_served: u64,
    pub presented_generation: Option<u64>,
    pub presentation: Option<crate::chat::presentation::Presentation>,
    pub presented_children: std::collections::HashMap<String, Vec<std::sync::Arc<Item>>>,
    pending: Option<Pending>,
    /// A reader can flush a delta. The next successful apply publishes its warning.
    pending_warning: Option<String>,
    naming_session: Option<String>,
    opening_title: Option<crate::chat::OpeningTitle>,
    opening_history_complete: bool,
    history_opening: Option<crate::chat::OpeningTitle>,
    /// Items whose receipts were busy during preflight. The actor takes
    /// these when it starts.
    pub(super) startup_receipt_retries: HashSet<String>,
    #[cfg(test)]
    after_history_item: Option<Box<dyn FnMut() + Send>>,
}

/// A reader of the live cache with a connection of its own. Each request sees
/// one committed WAL snapshot, including its cursor authority and the chunks it
/// names. One comes from [`Store::reader`] or [`SharedCache::reader`], which see
/// to it that what was written so far is in the file.
#[derive(Clone)]
pub(super) struct CacheReader {
    path: PathBuf,
    #[cfg(test)]
    pub(super) receipt_reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}
impl CacheReader {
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
        self.receipt_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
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
        self.shared.advance_epoch();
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
        self.pending_warning = Some(warning.into());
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
        let digest = sha256_hex(url.as_bytes());
        let path = self
            .directory
            .path
            .join(format!("image-{digest}.{extension}"));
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
        self.flush_pending()?;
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
                // Inside a transaction SQLite keeps what a savepoint would
                // have to restore, by default in a temporary file. For long
                // tool output that would write more than gathering saves.
                db.execute_batch(&format!("PRAGMA cache_size=-{}; PRAGMA wal_autocheckpoint=256; PRAGMA journal_size_limit=1048576; PRAGMA busy_timeout=0; PRAGMA temp_store=MEMORY; PRAGMA foreign_keys=ON;", PAGE_CACHE_BYTES / 1024)).map_err(|error| error.to_string())?;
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
                shared: SharedCache::new(CacheReader {
                    path,
                    #[cfg(test)]
                    receipt_reads: std::sync::Arc::default(),
                }),
                gathers: !diagnostic,
                gathered: false,
                by_itself: false,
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
                read_on_until: None,
                seeking: false,
                settles_until: None,
                asked_provider: None,
                answers_later: false,
                page_awaited: false,
                provider_unfetched: None,
                provider_floor: None,
                item_count: 0,
                window_rank: HistoryRank::default(),
                provider_rank: HistoryRank::default(),
                pending_earlier: None,
                pending_pivot: None,
                room: false,
                fill: Fill::Idle,
                own_short: false,
                latest_boundary: None,
                opening_history_end: None,
                startup_receipt_retries: HashSet::new(),
                dirty: true,
                changed: Some(Default::default()),
                edits: edits::Edits::new(),
                following: Default::default(),
                unread_served: 0,
                presented_generation: None,
                presentation: None,
                presented_children: Default::default(),
                pending: None,
                pending_warning: None,
                naming_session: None,
                opening_title: None,
                opening_history_complete: false,
                history_opening: None,
                #[cfg(test)]
                after_history_item: None,
            })
        }
    }
    /// The WAL grows by the pages of an open transaction that the page cache
    /// has no room for. Commit and truncate it once it is long. The truncation
    /// is best-effort: the writer has no busy timeout, so a checkpoint blocked
    /// by a reader returns at once and the next write retries it.
    fn trim_wal(&mut self) -> Result<(), StoreError> {
        if fs::metadata(self.directory.path.join("transcript.sqlite-wal"))
            .is_ok_and(|wal| wal.len() > WAL_LIMIT)
        {
            self.commit()?;
            let _ = self.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        }
        Ok(())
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
    /// Commits what was gathered and returns what an idle chat holds in memory
    /// besides the file itself: the WAL, and the page cache, whose pages are
    /// copies of the file's. The cache is shared by the process, so this also
    /// drops other connections' unused pages; they reload cheaply from the file
    /// when next needed.
    fn settle(&mut self) -> Result<(), StoreError> {
        self.commit()?;
        self.release_wal();
        let _ = self.db.execute_batch("PRAGMA shrink_memory");
        Ok(())
    }
    /// Whether the transcript holds the item `id`; on a failed read, that it
    /// does not.
    pub(super) fn holds(&self, id: &str) -> bool {
        self.exists(id).unwrap_or(false)
    }
    fn exists(&self, id: &str) -> Result<bool, StoreError> {
        self.db
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM items WHERE id=?1)")?
            .query_row([id], |row| row.get(0))
            .map_err(StoreError::from)
    }
    /// Every unbounded field becomes a byte-addressed chunk, so the serialized item
    /// holds identity alone. Oversized identity metadata is shortened in place, or
    /// replaced with an inline notice when it still cannot fit, without failing the
    /// conversation. Returns a non-fatal warning for unreadable inline media.
    pub(super) fn put(&mut self, item: Item, older: bool) -> Result<Option<String>, String> {
        self.put_inner(item, older).map_err(String::from)
    }
    fn put_inner(&mut self, item: Item, older: bool) -> Result<Option<String>, StoreError> {
        let origin = if older {
            ItemOrigin::History
        } else {
            ItemOrigin::Live { at: observed_at() }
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
            if let Some(replaced) = &write.replaced_id {
                self.changed(replaced);
            }
            self.changed(&write.id);
            self.dirty = true;
            #[cfg(test)]
            if !matches!(origin, ItemOrigin::Live { .. })
                && let Some(observe) = &mut self.after_history_item
            {
                observe();
            }
        }
        Ok((warning, changed))
    }

    /// Writes the row, body and indexes. The caller publishes the resident
    /// changes once its savepoint is released.
    fn write_item_at(
        &mut self,
        mut item: Item,
        origin: ItemOrigin,
        assigned: Option<i64>,
    ) -> Result<(Option<String>, Option<ItemWrite>), StoreError> {
        let older = !matches!(origin, ItemOrigin::Live { .. });
        let previous: Option<(String, i64, Vec<u8>, i64)> = match self
            .db
            .query_row(
                "SELECT ordinal,metadata,len0 FROM items WHERE id=?1",
                [&item.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
        {
            Some((ordinal, metadata, len0)) => Some((item.id.clone(), ordinal, metadata, len0)),
            None => {
                let notice_id = uncached_notice_id(&item.id);
                self.db
                    .query_row(
                        "SELECT ordinal,metadata,len0 FROM items WHERE id=?1",
                        [&notice_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?
                    .map(|(ordinal, metadata, len0)| (notice_id, ordinal, metadata, len0))
            }
        };
        if origin == ItemOrigin::RecognizedReceipt && previous.is_none() {
            return Ok((None, None));
        }
        if older && let Some((_, _, metadata, input_bytes)) = &previous {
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
        let old: Option<Item> = previous
            .as_ref()
            .map(|(_, _, metadata, _)| postcard::from_bytes(metadata))
            .transpose()?;
        match origin {
            ItemOrigin::Live { at } => item.observed(old.as_ref(), at),
            _ => item.read_back(old.as_ref()),
        }
        let mut preserve_input = false;
        if let Some(((previous_id, ..), old)) = previous.as_ref().zip(old)
            && *previous_id == item.id
        {
            // A reader's message the provider repeats keeps the place in its
            // turn it had when it first arrived.
            if !older && old.reader_message() && item.reader_message() {
                item.set_steered(old.steered());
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
        let (mut body0, mut body1, mut body2) = match &mut item.content {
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
            if metadata.len() <= METADATA_LIMIT {
                tracing::debug!(
                    item = brief(&item.id),
                    "Shortened an oversized transcript item to fit"
                );
            }
        }
        if metadata.len() > METADATA_LIMIT {
            if matches!(&item.content, ItemContent::Changes { .. }) {
                self.with_file_index(|store| {
                    store.file_index_incomplete = true;
                    store.files_removed(std::slice::from_ref(&item.id))
                })?;
            }
            tracing::debug!(
                item = brief(&item.id),
                "Replaced an oversized transcript item with an inline notice"
            );
            let notice_id = uncached_notice_id(&item.id);
            if previous.as_ref().is_some_and(|(id, ..)| *id == notice_id) {
                return Ok((warning, None));
            }
            item = uncached_notice(notice_id, &item);
            body0.clear();
            body1.clear();
            body2.clear();
            spans.clear();
            preserve_input = false;
            metadata = postcard::to_stdvec(&item)?;
        }
        let ordinal = match &previous {
            Some((_, ordinal, _, _)) => *ordinal,
            None => match assigned {
                Some(ordinal) => ordinal,
                None => self.edge_ordinals(older, 1)?[0],
            },
        };
        let len0 = if preserve_input {
            previous.as_ref().map_or(0, |(_, _, _, length)| *length)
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
        let replaced_id = previous
            .as_ref()
            .map(|(id, ..)| id)
            .filter(|id| id.as_str() != item.id.as_str())
            .cloned();
        let (copy_invalidated, indexed) = self.with_file_index(|store| {
            let mut copy_invalidated = false;
            if let Some(previous_id) = &replaced_id {
                store.files_removed(std::slice::from_ref(previous_id))?;
                copy_invalidated |= store
                    .db
                    .execute("DELETE FROM copy_sources WHERE item=?1", [previous_id])?
                    > 0;
                store
                    .db
                    .execute("DELETE FROM items WHERE id=?1", [previous_id])?;
            }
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
            copy_invalidated |= Self::copy_parent_put(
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
            replaced_id,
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

    /// Whether the agent said or did anything after the reader's newest
    /// message, as in a turn found already running that the message began.
    /// Another agent's delivery does not settle it. Most arrive during a turn
    /// the reader began, and stopping at one would let work they then steer
    /// fold. Where one did begin the turn, a message sent before the agent
    /// does anything there reads as a steer.
    /// The transcript read newest first stops at the first row that settles
    /// it, so this costs the rows since the agent last spoke or acted.
    pub(super) fn worked_since_reader(&mut self) -> bool {
        // What is held is the agent's latest work. If it can't be written it
        // stays held, and the next event's write reports the failure.
        let _ = self.flush_pending();
        let read = || -> Result<bool, StoreError> {
            let mut statement = self
                .db
                .prepare_cached("SELECT metadata FROM items ORDER BY ordinal DESC")?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let item: Item = postcard::from_bytes(&row.get::<_, Vec<u8>>(0)?)?;
                if item.reader_message() {
                    return Ok(false);
                }
                if item.role == Role::Assistant {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        read().unwrap_or(false)
    }

    fn ordinal(&self, id: &str) -> Result<Option<i64>, StoreError> {
        self.db
            .prepare_cached("SELECT ordinal FROM items WHERE id=?1")?
            .query_row([id], |row| row.get(0))
            .optional()
            .map_err(StoreError::from)
    }

    /// The database row representing provider item `id`: the item itself if
    /// cached under `id`, or its inline notice under [`uncached_notice_id`].
    fn stored_ordinal(&self, id: &str) -> Result<Option<(String, i64)>, StoreError> {
        if let Some(ordinal) = self.ordinal(id)? {
            return Ok(Some((id.to_owned(), ordinal)));
        }
        let notice_id = uncached_notice_id(id);
        Ok(self
            .ordinal(&notice_id)?
            .map(|ordinal| (notice_id, ordinal)))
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
                let (_, right) = self
                    .stored_ordinal(id)?
                    .ok_or("History anchor disappeared")?;
                let left = self.db.query_row(
                    "SELECT MAX(ordinal) FROM items WHERE ordinal<?1",
                    [right],
                    |row| row.get(0),
                )?;
                (left, Some(right))
            } else {
                let (_, left) = self
                    .stored_ordinal(after.unwrap())?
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
        self.gather()?;
        let transaction = self.db.savepoint()?;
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
        self.edits.all();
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
            if let Some((stored_id, ordinal)) = self.stored_ordinal(&item.id)? {
                // A recovered result can update a tool invoked well before
                // the tail. New rows from that record still belong at the tail.
                if !matches!(origin, ItemOrigin::RecoveredTail { .. }) {
                    if !run.is_empty() {
                        let ordinals =
                            self.history_ordinals(Some(&stored_id), after.as_deref(), run.len())?;
                        for (item, ordinal) in run.drain(..).zip(ordinals) {
                            warnings.extend(self.merge_item(item, origin, ordinal)?);
                        }
                    }
                    after = Some(stored_id);
                }
                // Keep the existing ordinal even when the recovered tail
                // settles a tool or replay classifies a fallback row.
                warnings.extend(self.merge_item(item, origin, ordinal)?);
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
                warnings.extend(self.merge_item(item, origin, ordinal)?);
            }
        }
        Ok(warnings)
    }

    /// A page too long for the WAL is committed in parts.
    fn merge_item(
        &mut self,
        item: Item,
        origin: ItemOrigin,
        ordinal: i64,
    ) -> Result<Option<String>, StoreError> {
        let (warning, _) = self.put_at(item, origin, Some(ordinal))?;
        self.trim_wal()?;
        Ok(warning)
    }

    pub(super) fn append_history(
        &mut self,
        mut append: super::super::protocol::HistoryAppend,
    ) -> Result<Vec<String>, String> {
        self.flush_pending()?;
        for item in &mut append.items {
            crate::chat::recognize_internal_prompt(item);
        }
        let stops = stop_evidence(&append.items);
        let after = if let Some(id) = append.after {
            if let Some((stored_id, _)) = self.stored_ordinal(&id)? {
                Some(stored_id)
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
        self.explain_stops(&stops)?;
        self.trim_wal()?;
        Ok(warnings)
    }

    /// Has the markers of stopped turns say so where cagents ended the turn.
    /// `ids` are the rows just written that [`stop_evidence`] names. A marker
    /// and the prompt after it can arrive apart and in either order: the
    /// prompt once the turn is carried on, the marker with an earlier page.
    fn explain_stops(&mut self, ids: &[String]) -> Result<(), StoreError> {
        for id in ids {
            let Some((mut marker, notice)) = self.explained_stop(id)? else {
                continue;
            };
            // Only what the row says changes, so it keeps its place and time.
            if crate::chat::explain_stop(&mut marker, notice) {
                self.gather()?;
                self.db.execute(
                    "UPDATE items SET metadata=?2 WHERE id=?1",
                    params![marker.id, postcard::to_stdvec(&marker)?],
                )?;
                self.changed(&marker.id);
                self.dirty = true;
            }
        }
        Ok(())
    }

    /// The marker of the stopped turn that row `id` is or follows, and what
    /// the prompt after it says of the stop.
    fn explained_stop(&self, id: &str) -> Result<Option<(Item, &'static str)>, StoreError> {
        let Some((ordinal, metadata)) = self
            .db
            .prepare_cached("SELECT ordinal,metadata FROM items WHERE id=?1")?
            .query_row([id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .optional()?
        else {
            return Ok(None);
        };
        let item: Item = postcard::from_bytes(&metadata)?;
        let is_marker = crate::chat::is_stopped_notice(&item.content);
        let mut statement = self.db.prepare_cached(if is_marker {
            "SELECT metadata FROM items WHERE ordinal>?1 ORDER BY ordinal"
        } else {
            "SELECT metadata FROM items WHERE ordinal<?1 ORDER BY ordinal DESC"
        })?;
        let mut rows = statement.query([ordinal])?;
        while let Some(row) = rows.next()? {
            let beside: Item = postcard::from_bytes(&row.get::<_, Vec<u8>>(0)?)?;
            // Notices of the provider's own can stand between the two.
            if beside.role == Role::System && !crate::chat::is_stopped_notice(&beside.content) {
                continue;
            }
            let (marker, next) = if is_marker {
                (item, beside)
            } else {
                (beside, item)
            };
            return Ok(crate::chat::stop_explained_by(&next).map(|notice| (marker, notice)));
        }
        Ok(None)
    }

    fn relocate_tail_rows(
        &mut self,
        after: Option<&str>,
        ids: Vec<String>,
    ) -> Result<(), StoreError> {
        let anchor_row = after
            .map(|id| self.stored_ordinal(id))
            .transpose()?
            .flatten();
        let after = anchor_row.as_ref().map(|(id, _)| id.as_str());
        let anchor = anchor_row
            .as_ref()
            .map_or(i64::MIN, |(_, ordinal)| *ordinal);
        let mut seen = HashSet::new();
        let mut rows = Vec::new();
        for id in &ids {
            if let Some((stored_id, ordinal)) = self.stored_ordinal(id)?
                && seen.insert(stored_id.clone())
                && ordinal > anchor
            {
                rows.push((stored_id, ordinal));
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
        self.gather()?;
        let transaction = self.db.savepoint()?;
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
        self.edits.all();
        self.provider_rank = HistoryRank::default();
        self.presented_cursors.clear();
        for (id, _) in rows {
            self.changed(&id);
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
            self.trim_wal()?;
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
        self.flush_pending()?;
        let count = events
            .as_slice()
            .iter()
            .filter(|event| matches!(event, Event::Item(_)))
            .count();
        // Rebalancing has its own savepoint and cursor updates.
        let mut ordinals = self.edge_ordinals(false, count)?.into_iter();
        let opening_title = self.opening_title.clone();
        let history_opening = self.history_opening.clone();
        let origin = ItemOrigin::Live { at: observed_at() };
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
                            store.write_item_at(item, origin, ordinals.next())?;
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
                    Event::TurnStarted
                    | Event::Status { .. }
                    | Event::Capabilities(_)
                    | Event::PromptSuggestionCleared
                    | Event::Composer { .. }
                    | Event::ComposerCleared => {
                        projected.push(event);
                    }
                    _ => return Err("Unexpected event while projecting a queued turn".into()),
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
                if let Some(replaced) = &write.replaced_id {
                    self.changed(replaced);
                }
                self.changed(&write.id);
                self.dirty = true;
                write.id
            })
            .collect();
        if let Some(warning) = self.pending_warning.take() {
            projected.insert(0, nonfatal(warning));
        }
        self.trim_wal()?;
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
        let mut events = match event {
            Event::History { .. } | Event::LatestHistory { .. } => {
                self.by_itself(|store| store.apply_event(event))?
            }
            _ => self.apply_event(event)?,
        };
        if let Some(warning) = self.pending_warning.take() {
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
        let stops = match &event {
            Event::Item(item) => stop_evidence(std::slice::from_ref(item)),
            Event::History { items, .. } | Event::LatestHistory { items, .. } => {
                stop_evidence(items)
            }
            _ => Vec::new(),
        };
        if matches!(
            event,
            Event::SubagentItem { .. }
                | Event::SubagentHistory { .. }
                | Event::SubagentItemsRemoved { .. }
                | Event::SubagentMerged { .. }
        ) {
            self.with_file_index(|store| store.index_child_event(&event))?;
        }
        let mut out = Vec::new();
        let can_keep_appending = match &event {
            Event::TextDelta { .. } | Event::ToolInputDelta { .. } | Event::OutputDelta { .. } => {
                true
            }
            Event::Item(item) => {
                repeats_whole(item)
                    && matches!(&self.pending, Some(Pending::Row(row)) if row.item.id == item.id)
            }
            // Claude echoes this identity before each live fragment.
            Event::Session { id, title: None } => self.naming_session.as_ref() == Some(id),
            _ => false,
        };
        self.observe_opening(&event, &mut out);
        let earlier = matches!(&event, Event::History { .. });
        if !can_keep_appending {
            self.flush_pending()?;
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
        match &event {
            Event::HistoryLoading(true) => {
                self.answers_later = true;
                self.page_awaited = true;
            }
            Event::HistoryLoading(false) => self.page_awaited = false,
            Event::History { .. } => self.answers_later &= self.page_awaited,
            _ => {}
        }
        match event {
            Event::OutputDelta { id, offset, delta } => {
                let now = observed_at();
                if let Some(Pending::Append(pending)) = &mut self.pending
                    && pending.id == id
                    && let AppendKind::Output {
                        field: _,
                        offset: base,
                    } = pending.kind
                    && base + pending.body.len() == offset
                    && pending.body.len() + delta.len() <= APPEND_BATCH_BYTES
                {
                    pending.body.push_str(&delta);
                    pending.at = now;
                    self.dirty = true;
                    return Ok(out);
                }
                self.flush_pending()?;
                let cached: Option<(Vec<u8>, usize, usize)> = self
                    .db
                    .prepare_cached("SELECT metadata,len0,len1 FROM items WHERE id=?1")?
                    .query_row([&id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                    .optional()?;
                let Some((metadata, len0, len1)) = cached else {
                    // Oversized identities are replaced with a notice by
                    // write_item_at without failing the chat. Ignore their
                    // later output appends too.
                    tracing::debug!(
                        item = brief(&id),
                        "Ignored output delta for uncached transcript item"
                    );
                    return Ok(out);
                };
                let item: Item = postcard::from_bytes(&metadata)?;
                let (field, length) = match item.content {
                    ItemContent::Command { .. } => (0, len0),
                    ItemContent::Tool { .. } => (1, len1),
                    _ => return Err("Output delta names a non-tool item".into()),
                };
                if length != offset {
                    return Err("Output delta does not follow the cached output".into());
                }
                let next = PendingAppend {
                    id,
                    kind: AppendKind::Output { field, offset },
                    body: delta,
                    began: now,
                    at: now,
                };
                if next.body.len() > APPEND_BATCH_BYTES {
                    self.append_output(&next, field, offset)?;
                } else {
                    self.pending = Some(Pending::Append(next));
                }
                self.dirty = true;
                return Ok(out);
            }
            Event::Item(item) => {
                // The first fragment is written, which gives the row its place.
                if repeats_whole(&item) && (self.pending.is_some() || self.exists(&item.id)?) {
                    self.pending = Some(Pending::Row(PendingRow {
                        item,
                        at: observed_at(),
                    }));
                    self.dirty = true;
                    return Ok(out);
                }
                // A provider replaying history event by event says when each
                // message came.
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
                // A merge that fails keeps the items it finished, and one
                // too long for the WAL is committed in parts. Publish partial
                // coverage before the first write, for readers that find the
                // cache like that. Paging follows the provider.
                if has_earlier || !items.is_empty() {
                    self.set_file_history_incomplete(true)?;
                }
                if self.provider_earlier != has_earlier {
                    self.edits.all();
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
                    self.opening_history_end =
                        self.stored_ordinal(&id)?.map(|(_, ordinal)| (id, ordinal));
                }
                self.set_file_history_incomplete(has_earlier)?;
                self.provider_earlier = has_earlier;
                if let Some(oldest) = oldest {
                    self.provider_floor = self.stored_ordinal(&oldest)?.map(|(_, ordinal)| ordinal);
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
                let at = observed_at();
                out.extend(
                    self.buffer_append(PendingAppend {
                        id,
                        kind: AppendKind::Text { role, thinking },
                        body: delta,
                        began: at,
                        at,
                    })?
                    .map(nonfatal),
                );
                return Ok(out);
            }
            Event::ToolInputDelta { id, offset, delta } => {
                let at = observed_at();
                out.extend(
                    self.buffer_append(PendingAppend {
                        id,
                        kind: AppendKind::ToolInput { offset },
                        body: delta,
                        began: at,
                        at,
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
                        let deleted = store.db.execute("DELETE FROM items WHERE id=?1", [&id])?;
                        if deleted > 0 {
                            removed += deleted;
                        } else {
                            let notice_id = uncached_notice_id(&id);
                            invalidated |= store
                                .db
                                .execute("DELETE FROM copy_sources WHERE item=?1", [&notice_id])?
                                > 0;
                            removed += store
                                .db
                                .execute("DELETE FROM items WHERE id=?1", [&notice_id])?;
                        }
                    }
                    Ok((invalidated, removed))
                })?;
                if removed > 0 {
                    self.item_count -= removed as u64;
                    self.window_rank = HistoryRank::default();
                    self.edits.all();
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
                self.presented_cursors.clear();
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
                self.edits.all();
                self.provider_rank = HistoryRank::default();
                self.cached_earlier = false;
                self.pending_earlier = None;
                self.pending_pivot = None;
                self.room = false;
                self.fill = Fill::Idle;
                self.own_short = false;
                self.latest_boundary = None;
                self.opening_history_end = None;
                self.dirty = true;
                out.push(Event::Reset { reason });
                self.trim_wal()?;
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
                self.settle()?;
                out.push(event);
                return Ok(out);
            }
            other => {
                out.push(other);
                return Ok(out);
            }
        }
        self.explain_stops(&stops)?;
        self.trim_wal()?;
        Ok(out)
    }
    fn buffer_append(&mut self, next: PendingAppend) -> Result<Option<String>, StoreError> {
        if let Some(Pending::Append(pending)) = &mut self.pending
            && pending.continues_with(&next)
        {
            pending.body.push_str(&next.body);
            pending.at = next.at;
            self.dirty = true;
            return Ok(None);
        }
        self.flush_pending()?;
        let warning = if next.body.len() > APPEND_BATCH_BYTES {
            self.write_append(&next)?
        } else {
            self.pending = Some(Pending::Append(next));
            None
        };
        self.dirty = true;
        Ok(warning)
    }

    pub(super) fn flush_pending(&mut self) -> Result<(), StoreError> {
        let Some(pending) = self.pending.take() else {
            return Ok(());
        };
        let written = match &pending {
            Pending::Append(append) => self.write_append(append),
            Pending::Row(row) => self.write_row(row),
        };
        match written {
            Ok(warning) => {
                if warning.is_some() {
                    self.pending_warning = warning;
                }
                Ok(())
            }
            Err(error) => {
                self.pending = Some(pending);
                Err(error)
            }
        }
    }

    fn write_row(&mut self, row: &PendingRow) -> Result<Option<String>, StoreError> {
        let origin = ItemOrigin::Live { at: row.at };
        let (warning, _) = self.put_at(row.item.clone(), origin, None)?;
        self.trim_wal()?;
        Ok(warning)
    }

    fn write_append(&mut self, append: &PendingAppend) -> Result<Option<String>, StoreError> {
        match append.kind {
            AppendKind::Text { role, thinking } => self.append_text(append, role, thinking),
            AppendKind::ToolInput { offset } => {
                self.append_tool_input(append, offset)?;
                Ok(None)
            }
            AppendKind::Output { field, offset } => {
                self.append_output(append, field, offset)?;
                Ok(None)
            }
        }
    }

    fn append_output(
        &mut self,
        append: &PendingAppend,
        field: i64,
        offset: usize,
    ) -> Result<(), StoreError> {
        let (id, delta) = (append.id.as_str(), append.body.as_str());
        let cached: Option<(Vec<u8>, usize, usize)> = self
            .db
            .prepare_cached("SELECT metadata,len0,len1 FROM items WHERE id=?1")?
            .query_row([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .optional()?;
        let Some((metadata, len0, len1)) = cached else {
            return Ok(());
        };
        let mut item: Item = postcard::from_bytes(&metadata)?;
        let (expected_field, length) = match item.content {
            ItemContent::Command { .. } => (0, len0),
            ItemContent::Tool { .. } => (1, len1),
            _ => return Err("Output delta names a non-tool item".into()),
        };
        if expected_field != field || length != offset {
            return Err("Output delta does not follow the cached output".into());
        }
        item.grew(append.began, append.at);
        let metadata = postcard::to_stdvec(&item)?;
        self.gather()?;
        let transaction = self.db.savepoint()?;
        insert_body(&transaction, id, field, offset as i64, delta)?;
        let update = if field == 0 {
            "UPDATE items SET len0=len0+?2,metadata=?3 WHERE id=?1"
        } else {
            "UPDATE items SET len1=len1+?2,metadata=?3 WHERE id=?1"
        };
        transaction
            .prepare_cached(update)?
            .execute(params![id, delta.len(), metadata])?;
        // The output is what Copy reads of a step, and grows in place.
        Self::copy_parent_append(&transaction, id, delta.len())?;
        transaction.commit()?;
        self.changed(id);
        self.trim_wal()?;
        Ok(())
    }

    fn append_tool_input(
        &mut self,
        append: &PendingAppend,
        offset: usize,
    ) -> Result<(), StoreError> {
        let (id, delta) = (append.id.as_str(), append.body.as_str());
        let cached: Option<(Vec<u8>, usize)> = self
            .db
            .prepare_cached("SELECT metadata,len0 FROM items WHERE id=?1")?
            .query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let Some((metadata, length)) = cached else {
            tracing::debug!(
                item = brief(id),
                "Ignored input delta for uncached transcript item"
            );
            return Ok(());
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
            return Ok(());
        }
        item.grew(append.began, append.at);
        let metadata = postcard::to_stdvec(&item)?;
        self.gather()?;
        let transaction = self.db.savepoint()?;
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
        self.trim_wal()?;
        Ok(())
    }

    fn append_text(
        &mut self,
        append: &PendingAppend,
        role: Role,
        thinking: bool,
    ) -> Result<Option<String>, StoreError> {
        let (id, delta) = (append.id.as_str(), append.body.as_str());
        let mut warning = None;
        if !self.exists(id)? {
            if self.exists(&uncached_notice_id(id))? {
                tracing::debug!(
                    item = brief(id),
                    "Ignored text delta for uncached transcript item"
                );
                return Ok(None);
            }
            let (notice, _) = self.put_at(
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
                ItemOrigin::Live { at: append.began },
                None,
            )?;
            warning = notice;
            self.copy_remove(&[id.to_owned()])?;
            if !self.exists(id)? {
                // The item could not be cached. Removing its copy source can
                // still leave a checkpoint due.
                self.trim_wal()?;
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
            item.grew(append.began, append.at);
            let stamped = postcard::to_stdvec(&item)?;
            self.gather()?;
            let transaction = self.db.savepoint()?;
            insert_body(&transaction, id, 0, length, delta)?;
            transaction.execute(
                "UPDATE items SET len0=len0+?2,metadata=?3 WHERE id=?1",
                params![id, delta.len() as i64, stamped],
            )?;
            Self::copy_parent_append(&transaction, id, delta.len())?;
            transaction.commit()?;
            self.changed(id);
        }
        self.trim_wal()?;
        Ok(warning)
    }
    /// Slide the window toward earlier history. It keeps the older half of
    /// what is displayed, where a reader paging back is, and fills the rest
    /// from before it.
    ///
    /// A reader who comes to the oldest cached item again within
    /// [`ASKS_AGAIN`] is on the way back through the conversation, as Home
    /// and a long scroll are. The provider's pages are then read on without
    /// waiting to be asked for each, if it has them at hand: a page is a
    /// hundred records, and a long conversation has a thousand pages.
    pub fn earlier(&mut self) -> Result<PageResult, String> {
        let page = self.earlier_page()?;
        let now = std::time::Instant::now();
        // They have seen where the window went, and go on from there.
        self.seeking = false;
        self.settles_until = None;
        let on_the_way = if page == PageResult::AskProvider {
            self.asked_provider
                .replace(now)
                .is_some_and(|last| now.duration_since(last) < ASKS_AGAIN)
        } else {
            self.reading_on()
        };
        if on_the_way && !self.answers_later {
            self.read_on(READ_AHEAD);
        }
        Ok(page)
    }
    fn earlier_page(&mut self) -> Result<PageResult, String> {
        // The reader's own request follows, and its error is theirs.
        if self.fill == Fill::Ended {
            self.fill = Fill::Unanswered;
        }
        // A page can have arrived since the window was built, as one `fill`
        // asked for may have.
        let arrived = match self.first {
            Some((ordinal, _)) if self.dirty => self
                .db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM items WHERE ordinal<?1)",
                    [ordinal],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(|e| e.to_string())?,
            _ => false,
        };
        // Building the window again shows it: one with room grows into it.
        if self.room && arrived {
            return Ok(PageResult::Cached);
        }
        if self.cached_earlier || arrived {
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
    /// last window built is current, unless they are read on
    /// ([`Store::read_on`]). A conversation whose window nobody reads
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
        self.own_short = false;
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
    /// The page takes more reading than a window with room for it is worth.
    /// It waits until someone asks for it.
    pub(super) fn history_put_off(&mut self) {
        self.history_failed();
        self.fill = Fill::PutOff;
    }
    /// Whether someone asks for the page [`Store::fill`] would, rather than
    /// the window having room for it.
    pub(super) fn fill_is_asked_for(&self) -> bool {
        self.own_short || self.reading_on()
    }
    /// Has the provider's earlier pages read one after another for the next
    /// `time`, whether or not anyone reads the window meanwhile.
    fn read_on(&mut self, time: std::time::Duration) {
        self.read_on_until = self
            .read_on_until
            .max(Some(std::time::Instant::now() + time));
    }
    /// Whether pages are read on now. They wait for a reader who has just
    /// moved the window to be shown where it went.
    fn reading_on(&self) -> bool {
        let now = std::time::Instant::now();
        !self.seeking
            && self.settles_until.is_none_or(|until| until <= now)
            && self.read_on_until.is_some_and(|until| now < until)
    }
    /// Whether [`Store::fill`] would ask for a page now.
    pub(super) fn wants_fill(&self) -> bool {
        let wanted = self.own_short
            || (self.room && !self.dirty)
            || (self.reading_on() && (!self.dirty || !self.answers_later));
        wanted
            && self.provider_earlier
            && (self.fill == Fill::Idle || (self.fill == Fill::PutOff && self.fill_is_asked_for()))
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
        self.flush_pending()?;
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
        // A page read before this window is shown would put other items at
        // its indexes. The reader's next request reads on from there, and a
        // search does once the window has settled.
        self.read_on_until = None;
        self.seeking = true;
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
        self.flush_pending()?;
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
                item.ended(observed_at());
                let id: String = row.get(0).map_err(|e| e.to_string())?;
                stopped.push((id, postcard::to_stdvec(&item).map_err(|e| e.to_string())?));
            }
        }
        drop(rows);
        drop(statement);
        self.gather()?;
        let transaction = self.db.savepoint().map_err(|e| e.to_string())?;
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
        self.edits.changed(id);
        if let Some(changed) = &mut self.changed {
            changed.insert(id.into());
            if changed.len() > WINDOW_ITEMS * 2 {
                self.changed = None;
            }
        }
    }
    pub(super) fn window(&mut self) -> Result<Window, String> {
        self.window_reusing(&mut Vec::new())
    }
    #[cfg(test)]
    pub(crate) fn items_for_test(&mut self) -> Vec<std::sync::Arc<Item>> {
        self.window().unwrap().items
    }
    /// Fills `snapshot` with the newest window of the conversation, as a
    /// reader at its end is shown, wherever the window readers share was
    /// moved to. That window, what changed since it was last read and the
    /// page it waits for stay as they are.
    pub(super) fn newest_into(
        &mut self,
        snapshot: &mut crate::chat::Snapshot,
    ) -> Result<(), String> {
        self.apart(snapshot, Place::Newest, Extent::SHARED)
            .map(|_| ())
    }
    /// Fills `snapshot` with a window of one reader's own, which leaves the
    /// one readers share as [`Self::newest_into`] does. It ends with the
    /// conversation, or right before the row `ask.before` names, and holds
    /// at least `ask.rows` rows as far as it can. Everything from `ask.from`
    /// on is in it, except the newest rows once they no longer fit. Returns
    /// whether it can hold no more, and what the provider has before it when
    /// the cached history ran out first. Then [`Store::fill`] asks for one
    /// more page.
    pub(super) fn own_into(
        &mut self,
        snapshot: &mut crate::chat::Snapshot,
        ask: &crate::chat::own_window::Ask,
        live: bool,
    ) -> Result<(bool, crate::chat::find::Earlier), String> {
        use crate::chat::find::Earlier;
        self.flush_pending()?;
        let place = |row: &Option<String>| match row {
            Some(row) => self.place(row).map_err(String::from),
            None => Ok(None),
        };
        let extent = |rows| Extent {
            rows,
            most: OWN_WINDOW_ITEMS,
            bytes: OWN_WINDOW_BYTES,
        };
        let rows = (ask.rows as usize).clamp(1, OWN_WINDOW_ITEMS);
        // A row that is gone leaves the reader the newest messages.
        let before = place(&ask.before)?;
        if before.is_none()
            && let Some(from) = place(&ask.from)?
        {
            let (full, _) = self.apart(snapshot, Place::From(from), extent(OWN_WINDOW_ITEMS))?;
            if snapshot.has_later || snapshot.items.len() >= rows {
                return Ok((full, Earlier::None));
            }
            // Read back from the end, a window of more rows than that has
            // them all.
        }
        let place = before.map_or(Place::Newest, Place::Before);
        let (full, all) = self.apart(snapshot, place, extent(rows))?;
        let short = !full && all && snapshot.items.len() < rows;
        let earlier = if !short || !self.provider_earlier {
            Earlier::None
        } else if !live {
            Earlier::NeedsResume
        } else if matches!(self.fill, Fill::Unanswered | Fill::Ended) && !ask.more {
            Earlier::Failed
        } else {
            if matches!(self.fill, Fill::Unanswered | Fill::Ended) {
                self.fill = Fill::Idle;
            }
            // The page on its way may be enough.
            self.own_short = self.fill != Fill::Requested;
            Earlier::Loading
        };
        Ok((full, earlier))
    }
    /// Which state of the rows a window of one reader's own shows now.
    pub(super) fn own_rows(&self) -> u64 {
        self.edits.revision()
    }
    /// Whether every row up to the latest one `held` names is as it was when
    /// the reader was given them, with none before it added or gone.
    pub(super) fn still_holds(
        &mut self,
        held: &crate::chat::own_window::Held,
    ) -> Result<bool, String> {
        self.flush_pending()?;
        let Some((last, _)) = self.place(&held.last)? else {
            return Ok(false);
        };
        let Some(changed) = self.edits.since(held.rows) else {
            return Ok(false);
        };
        for id in changed {
            if self.ordinal(id)?.is_none_or(|at| at <= last) {
                return Ok(false);
            }
        }
        Ok(true)
    }
    /// Whether the window readers share is the one at the conversation's end,
    /// following it, so that a reader who wants the newest can have that.
    pub(super) fn follows_newest(&self) -> bool {
        self.reading == Reading::Newest && self.end.is_none() && self.forward.is_none()
    }
    /// Where a row that was presented is now.
    fn place(&self, row: &str) -> Result<Option<Cursor>, StoreError> {
        if let Some(ordinal) = self.ordinal(row)? {
            return Ok(Some((ordinal, 0)));
        }
        match crate::chat::TranscriptPart::parse(row) {
            Some(part) => Ok(self
                .ordinal(part.item)?
                .map(|ordinal| (ordinal, part.index))),
            None => Ok(None),
        }
    }
    /// Fills `snapshot` with a window read from `place`, with the shared one
    /// set aside meanwhile. Returns whether it can hold no more, and whether
    /// it starts where the cached history does.
    fn apart(
        &mut self,
        snapshot: &mut crate::chat::Snapshot,
        place: Place,
        extent: Extent,
    ) -> Result<(bool, bool), String> {
        self.flush_pending()?;
        let shared = self.set_window_aside();
        match place {
            Place::Newest => {}
            Place::Before(row) => self.end = Some(row),
            Place::From(row) => self.forward = Some(row),
        }
        let read = self.window_within(&mut Vec::new(), extent).map(|window| {
            self.publish_copy_sources(snapshot);
            snapshot.items = window.items;
            snapshot.has_earlier = window.has_earlier;
            snapshot.has_later = window.has_later;
            snapshot.history = window.history;
            (window.full, !self.cached_earlier)
        });
        self.put_window_back(shared);
        read
    }
    /// Leaves the state of a window that follows the conversation's end and
    /// was never built.
    fn set_window_aside(&mut self) -> SharedWindow {
        SharedWindow {
            dirty: self.dirty,
            end: self.end.take(),
            first: self.first.take(),
            newest: self.newest.take(),
            reaches_end: std::mem::take(&mut self.reaches_end),
            middle: self.middle.take(),
            forward: self.forward.take(),
            slide: self.slide.take(),
            paging: std::mem::take(&mut self.paging),
            seeking: std::mem::take(&mut self.seeking),
            reading: std::mem::replace(&mut self.reading, Reading::Newest),
            cached_earlier: std::mem::take(&mut self.cached_earlier),
            room: std::mem::take(&mut self.room),
            window_rank: std::mem::take(&mut self.window_rank),
            changed: self.changed.take(),
            copy_projection: std::mem::take(&mut self.copy_projection),
            presented_cursors: std::mem::take(&mut self.presented_cursors),
        }
    }
    fn put_window_back(&mut self, shared: SharedWindow) {
        let SharedWindow {
            dirty,
            end,
            first,
            newest,
            reaches_end,
            middle,
            forward,
            slide,
            paging,
            seeking,
            reading,
            cached_earlier,
            room,
            window_rank,
            changed,
            copy_projection,
            presented_cursors,
        } = shared;
        self.dirty = dirty;
        self.end = end;
        self.first = first;
        self.newest = newest;
        self.reaches_end = reaches_end;
        self.middle = middle;
        self.forward = forward;
        self.slide = slide;
        self.paging = paging;
        self.seeking = seeking;
        self.reading = reading;
        self.cached_earlier = cached_earlier;
        self.room = room;
        self.window_rank = window_rank;
        self.changed = changed;
        self.copy_projection = copy_projection;
        self.presented_cursors = presented_cursors;
    }
    pub(super) fn window_reusing(
        &mut self,
        previous: &mut Vec<std::sync::Arc<Item>>,
    ) -> Result<Window, String> {
        self.window_within(previous, Extent::SHARED)
    }
    fn window_within(
        &mut self,
        previous: &mut Vec<std::sync::Arc<Item>>,
        extent: Extent,
    ) -> Result<Window, String> {
        self.flush_pending()?;
        let mut copy_projection = Vec::new();
        // The provider can choose the same ID as a generated part. The
        // database record and part index name the resident allocation.
        let mut old: std::collections::HashMap<
            Cursor,
            (
                &std::sync::Arc<Item>,
                &Option<crate::chat::TextCopySource>,
                usize,
                (usize, u64),
                Option<&str>,
            ),
        > = std::collections::HashMap::with_capacity(self.presented_cursors.len());
        let mut old_parts: std::collections::HashMap<i64, usize> =
            std::collections::HashMap::with_capacity(self.presented_cursors.len());
        for (entry, (item, source)) in self
            .presented_cursors
            .iter()
            .zip(previous.iter().zip(&self.copy_projection))
        {
            old.insert(
                entry.cursor,
                (
                    item,
                    source,
                    entry.size,
                    (entry.metadata_len, entry.metadata_hash),
                    entry.owner_id.as_deref(),
                ),
            );
            old_parts.entry(entry.cursor.0).or_insert(entry.parts);
        }
        let mut reused = std::collections::HashSet::new();
        let copy_cache = self.copy_cache;
        let records = {
            let query = if self.forward.is_some() {
                "SELECT items.id,items.ordinal,items.metadata,items.len0,items.len1,items.len2,items.spans,
                        copy_sources.token,copy_sources.revision,copy_sources.bytes
                 FROM items
                 LEFT JOIN copy_sources ON copy_sources.item=items.id
                 WHERE items.ordinal>=?1 ORDER BY items.ordinal ASC LIMIT ?2"
            } else {
                "SELECT items.id,items.ordinal,items.metadata,items.len0,items.len1,items.len2,items.spans,
                        copy_sources.token,copy_sources.revision,copy_sources.bytes
                 FROM items
                 LEFT JOIN copy_sources ON copy_sources.item=items.id
                 WHERE items.ordinal<=?1 ORDER BY items.ordinal DESC LIMIT ?2"
            };
            let mut statement = self.db.prepare_cached(query).map_err(|e| e.to_string())?;
            let rows = statement
                .query_map(
                    [
                        self.forward
                            .or(self.end)
                            .map_or(i64::MAX, |cursor| cursor.0),
                        // One more tells whether anything is left.
                        extent.rows as i64 + 1,
                    ],
                    |row| {
                        let copy_source = match row.get::<_, Option<u64>>(7)? {
                            Some(token) => Some(crate::chat::TextCopySource {
                                cache: copy_cache,
                                scope: crate::chat::TextCopyScope::Conversation,
                                token,
                                revision: row.get(8)?,
                                bytes: row.get(9)?,
                            }),
                            None => None,
                        };
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, Vec<u8>>(2)?,
                            row.get::<_, i64>(3)? as usize,
                            row.get::<_, i64>(4)? as usize,
                            row.get::<_, i64>(5)? as usize,
                            row.get::<_, Vec<u8>>(6)?,
                            copy_source,
                        ))
                    },
                )
                .map_err(|e| e.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?
        };
        let mut items = Vec::new();
        let mut cursors: Vec<PresentedCursor> = Vec::new();
        let mut bytes = 0;
        let mut first = None;
        let mut newest = None;
        // How many parts the newest item has, which says whether the window
        // ends inside it.
        let mut newest_parts = 0;
        // Whether the budget, rather than the cached history, ended the window.
        let mut full = false;
        // Whether that was the budget for bytes, which more rows don't help.
        let mut heavy = false;
        'records: for (id, ordinal, metadata, len0, len1, len2, spans_bytes, joined_copy_source) in
            records
        {
            let unchanged = self
                .changed
                .as_ref()
                .is_some_and(|changed| !changed.contains(&id));
            let fingerprint = metadata_fingerprint(&metadata);
            let mut decoded: Option<Item> = None;
            let mut decoded_spans: Option<Vec<usize>> = None;
            let parts = if unchanged
                && let Some(&cached_parts) = old_parts.get(&ordinal)
                && old
                    .get(&(ordinal, 0))
                    .is_none_or(|(_, _, _, prev_fp, _)| *prev_fp == fingerprint)
            {
                cached_parts
            } else {
                let base: Item = postcard::from_bytes(&metadata).map_err(|e| e.to_string())?;
                let excerpted = matches!(
                    base.content,
                    ItemContent::Command { .. } | ItemContent::Tool { .. }
                );
                let parts = if excerpted {
                    1
                } else {
                    len0.max(1).div_ceil(PART_BYTES)
                };
                decoded = Some(base);
                parts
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
                // Fast path: unchanged rows already in the previous window keep
                // their resident Arc without deserializing metadata, spans, or
                // re-querying UTF-8/line chunk boundaries.
                if unchanged
                    && let Some(&(previous_item, prev_source, cached_size, prev_fp, prev_owner)) =
                        old.get(&(ordinal, part))
                    && prev_fp == fingerprint
                    && (if part == 0 {
                        previous_item.id == id
                    } else {
                        prev_owner == Some(id.as_str())
                    })
                    && *prev_source == joined_copy_source
                {
                    if !items.is_empty()
                        && (bytes + cached_size > extent.bytes || items.len() >= extent.rows)
                    {
                        full = true;
                        heavy = bytes + cached_size > extent.bytes;
                        break 'records;
                    }
                    reused.insert((ordinal, part));
                    newest = Some(
                        newest.map_or((ordinal, part), |old: Cursor| old.max((ordinal, part))),
                    );
                    if newest == Some((ordinal, part)) {
                        newest_parts = parts;
                    }
                    first =
                        Some(first.map_or((ordinal, part), |old: Cursor| old.min((ordinal, part))));
                    bytes += cached_size;
                    copy_projection.push(joined_copy_source.clone());
                    cursors.push(PresentedCursor {
                        cursor: (ordinal, part),
                        size: cached_size,
                        parts,
                        metadata_len: fingerprint.0,
                        metadata_hash: fingerprint.1,
                        owner_id: (part > 0).then(|| id.clone()),
                    });
                    items.push(std::sync::Arc::clone(previous_item));
                    continue;
                }
                if decoded.is_none() {
                    decoded = Some(postcard::from_bytes(&metadata).map_err(|e| e.to_string())?);
                }
                let base = decoded.as_ref().unwrap();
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
                if !items.is_empty() && (bytes + size > extent.bytes || items.len() >= extent.rows)
                {
                    full = true;
                    heavy = bytes + size > extent.bytes;
                    break 'records;
                }
                let copy_source = if text_copy::copy_field(base).is_some() {
                    joined_copy_source.clone()
                } else {
                    None
                };
                if unchanged
                    && let Some(&(previous_item, source, _, _, _)) = old.get(&(ordinal, part))
                    && previous_item.id == item_id
                    && *source == copy_source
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
                    cursors.push(PresentedCursor {
                        cursor: (ordinal, part),
                        size,
                        parts,
                        metadata_len: fingerprint.0,
                        metadata_hash: fingerprint.1,
                        owner_id: (part > 0).then(|| id.clone()),
                    });
                    items.push(std::sync::Arc::clone(previous_item));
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
                        if decoded_spans.is_none() {
                            decoded_spans = Some(
                                postcard::from_bytes(&spans_bytes).map_err(|e| e.to_string())?,
                            );
                        }
                        let mut lengths = decoded_spans.as_deref().unwrap().iter();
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
                if !items.is_empty() && (bytes + size > extent.bytes || items.len() >= extent.rows)
                {
                    full = true;
                    heavy = bytes + size > extent.bytes;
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
                cursors.push(PresentedCursor {
                    cursor: (ordinal, part),
                    size,
                    parts,
                    metadata_len: fingerprint.0,
                    metadata_hash: fingerprint.1,
                    owner_id: (part > 0).then(|| id.clone()),
                });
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
                return self.window_within(previous, extent);
            }
            if self.forward.is_none()
                && let Some(cursor) = self.first
                && first == Some(cursor)
                && self.end == Some((cursor.0, cursor.1 + 1))
            {
                self.end = Some(cursor);
                return self.window_within(previous, extent);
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
                    return self.window_within(previous, extent);
                }
                Some(Slide::Later { from })
                    if self.forward.is_some()
                        && newest.is_some_and(|newest| newest <= from)
                        && self.forward != Some(from) =>
                {
                    self.forward = Some(from);
                    return self.window_within(previous, extent);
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
            return self.window_within(previous, extent);
        }
        // A deleted tail can leave a forward window beyond every remaining
        // row. Recover the newest page before publishing an empty transcript.
        if items.is_empty() && self.forward.is_some() && self.item_count != 0 {
            self.latest();
            return self.window_within(previous, extent);
        }
        if self.forward.is_none() {
            items.reverse();
            copy_projection.reverse();
            cursors.reverse();
        }
        // The UI measures the kept halves around the item at the same index
        // of the window (`scroll::Pivot`), so the two must agree.
        self.middle = cursors.get(cursors.len() / 2).map(|entry| entry.cursor);
        self.room = !full && items.len() < extent.rows && self.forward.is_none();
        self.cached_earlier = match first {
            Some((ordinal, part)) => {
                part > 0
                    || self
                        .db
                        .prepare_cached("SELECT EXISTS(SELECT 1 FROM items WHERE ordinal<?1)")
                        .and_then(|mut stmt| stmt.query_row([ordinal], |row| row.get::<_, bool>(0)))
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
                    .prepare_cached("SELECT EXISTS(SELECT 1 FROM items WHERE ordinal>?1)")
                    .and_then(|mut stmt| stmt.query_row([ordinal], |row| row.get::<_, bool>(0)))
                    .map_err(|e| e.to_string())?
        } else {
            self.db
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM items)")
                .and_then(|mut stmt| stmt.query_row([], |row| row.get::<_, bool>(0)))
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
                let shown = cursors
                    .chunk_by(|left, right| left.cursor.0 == right.cursor.0)
                    .count() as u64;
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
            .filter(|(_, entry)| !reused.contains(&entry.cursor))
            .map(|(item, entry)| {
                let previous = old
                    .get(&entry.cursor)
                    .map(|(item, _, _, _, _)| item.as_ref())
                    .filter(|previous| previous.id == item.id);
                crate::chat::presentation::ItemChange::between(previous, item)
            })
            .collect();
        drop(old);
        self.copy_projection = copy_projection;
        self.presented_cursors = cursors;
        previous.clear();
        self.dirty = false;
        if std::mem::take(&mut self.seeking) {
            self.settles_until = Some(std::time::Instant::now() + SEEK_SETTLES);
        }
        self.paging = false;
        self.slide = None;
        self.changed = Some(Default::default());
        Ok(Window {
            full: heavy || items.len() >= extent.most,
            items,
            changes,
            has_earlier: self.cached_earlier || self.provider_earlier,
            has_later,
            history,
        })
    }
}
/// Marks display text that was trimmed to stay within its cache budget.
const SHORTENED: &str = "… (shortened)";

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
            shorten(label, NAME_BYTES);
            shorten(command, NAME_BYTES);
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
            shorten(query, NAME_BYTES);
            let mut budget = BULK_BYTES;
            results.retain_mut(|result| {
                shorten(&mut result.title, NAME_BYTES);
                clamp(&mut result.url, NAME_BYTES);
                let spent = result.title.len() + result.url.len() + ELEMENT_BYTES;
                let Some(room) = budget.checked_sub(spent) else {
                    return false;
                };
                shorten(&mut result.snippet, room);
                budget = room - result.snippet.len();
                true
            });
        }
        ItemContent::Tool { name, .. } => shorten(name, NAME_BYTES),
        ItemContent::Delivery {
            from,
            sender,
            summary,
            ..
        } => {
            clamp(from, NAME_BYTES);
            clamp(sender, NAME_BYTES);
            shorten(summary, NAME_BYTES);
        }
        // Prose and attachments keep nothing but their role and ID here; their
        // text was already taken out into chunks.
        ItemContent::Text { .. } | ItemContent::Image { .. } => {}
    }
}
/// Truncates display text to at most `limit` bytes without splitting a UTF-8
/// sequence, ending with [`SHORTENED`] when trimmed and `limit` has room.
fn shorten(text: &mut String, limit: usize) {
    if text.len() <= limit {
        return;
    }
    let Some(keep) = limit.checked_sub(SHORTENED.len()) else {
        clamp(text, limit);
        return;
    };
    clamp(text, keep);
    text.push_str(SHORTENED);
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
/// Bounded, deterministic ID for the inline notice that replaces an item whose
/// identity metadata still exceeds [`METADATA_LIMIT`] after [`shrink`].
fn uncached_notice_id(id: &str) -> String {
    format!("cagents-uncached:{}", sha256_hex(id.as_bytes()))
}
/// Plain-language transcript notice placed where an uncacheable item was,
/// instead of failing the conversation.
fn uncached_notice(id: String, original: &Item) -> Item {
    let summary = match &original.content {
        ItemContent::Command { .. } | ItemContent::Tool { .. } => {
            "A tool call here was too large to show"
        }
        ItemContent::Changes { .. } => "An edit here was too large to show",
        ItemContent::WebSearch { .. } => "A web search here was too large to show",
        ItemContent::Image { .. } => "An image here was too large to show",
        ItemContent::Text { .. } | ItemContent::Delivery { .. } => {
            "A message here was too large to show"
        }
    };
    Item {
        id,
        role: Role::System,
        content: ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary: summary.into(),
            body: String::new(),
        },
        started_at: original.started_at,
        at: original.at,
    }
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
mod tests;
