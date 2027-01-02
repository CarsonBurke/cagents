//! What a provider transcript says about its conversation, read once and then
//! only as it grows.
//!
//! Transcripts are append-only, so a scan keeps its place and its findings:
//! a transcript that grew is read from where the last scan stopped, after
//! checking that the bytes before that point are still the ones it read. Only
//! records whose text could matter are parsed; the rest are skipped by a
//! substring test, which keeps a first read of a large history cheap.
use crate::agent::codex::{GoalRecord, goal_record, long_goal};
use crate::{agent::Provider, chat::harness};
use memchr::memmem;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// A record longer than this is skipped. A prompt may hold a long paste or
/// carry pictures, in all up to the 30 MiB that Claude takes in a request.
const MAX_RECORD_BYTES: usize = 32 << 20;
/// How much of one part of a message is read.
const PART_BYTES: usize = 256 * 1024;
/// Bytes compared before a scan's offset to confirm the file only grew.
pub(crate) const BOUNDARY_BYTES: u64 = 256;
/// How much of a prompt or reply is kept for the preview.
const EXCERPT_CHARS: usize = 600;
/// How much of everything the user asked is kept for search.
const ASKED_CHARS: usize = 1_500;
const READ_CHUNK: usize = 1 << 20;
/// Transcripts larger than this are dropped from the page cache once read,
/// so indexing a large history does not push out what the desktop is using.
const UNCACHE_BYTES: u64 = 16 << 20;
/// As [`UNCACHE_BYTES`], for reading everything that was said: that goes
/// through every transcript there is, most of them never read again.
#[cfg(feature = "host")]
const UNCACHE_SAID_BYTES: u64 = 1 << 20;

/// The task of a conversation that another session started as its agent. That
/// session wrote it, so it is never shown as the reader's.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    /// What the session that gave it is called.
    pub from: String,
    /// An excerpt, as the prompts are kept.
    pub text: String,
}

/// What the picker shows of a conversation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub id: String,
    /// The directory the conversation ran in, as its provider recorded it.
    pub directory: PathBuf,
    pub branch: Option<String>,
    pub model: Option<String>,
    /// The name the reader or the provider gave it, if any.
    pub name: Option<String>,
    pub first_prompt: Option<String>,
    /// The title its requests give it: that of the first that names a task,
    /// else of the first with words. A device's older daemon sends none.
    #[serde(default)]
    pub request: Option<String>,
    pub last_prompt: Option<String>,
    pub last_reply: Option<String>,
    /// Messages the reader wrote, and replies the provider gave.
    pub prompts: u32,
    pub replies: u32,
    /// What the reader asked across the conversation, a message to a line,
    /// bounded, for search.
    pub asked: String,
    /// What it was started with, when another session started it. A device's
    /// older daemon sends none. The last field, for [`Scan::from_saved`].
    #[serde(default)]
    pub task: Option<Task>,
}

impl Summary {
    /// The conversation's title: its name, or what it was asked, as its chat
    /// calls it, or else the task another session gave it.
    pub fn title(&self) -> Option<String> {
        use crate::workspace_model::request_title;
        self.name
            .clone()
            .or_else(|| self.request.clone())
            .or_else(|| request_title(self.first_prompt.as_deref()?))
            .or_else(|| request_title(&self.task.as_ref()?.text))
    }

    /// The messages the reader wrote, the replies and the task.
    pub fn messages(&self) -> u32 {
        self.prompts + self.replies + u32::from(self.task.is_some())
    }
}

/// A scan's place in a transcript and what it has found so far.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Scan {
    offset: u64,
    /// A hash of the bytes just before `offset`, or of all of them once the
    /// scan is a settled negative.
    boundary: u64,
    /// `None` until a record declares the conversation, then whether it is
    /// one that can be resumed on its own.
    identity: Option<Option<(String, PathBuf)>>,
    custom: Option<String>,
    generated: Option<String>,
    summary_title: Option<String>,
    /// Directories a Claude conversation's records ran in, the first few,
    /// and whether each came from a record of its own rather than one a
    /// fork copied from the conversation it was forked from.
    directories: Vec<(PathBuf, bool)>,
    /// The user set a Codex goal whose text is in a record still to come,
    /// which a later read may be the one to reach.
    long_goal_asked: bool,
    /// The last field, for [`Scan::from_saved`].
    found: Summary,
}

impl Scan {
    /// Reads a scan as [`postcard`] saved it. One saved before there was a
    /// [`Summary::task`] ends where that is now, and is read as without one.
    #[cfg(feature = "host")]
    pub(crate) fn from_saved(mut bytes: Vec<u8>) -> Option<Self> {
        postcard::from_bytes(&bytes)
            .or_else(|_| {
                bytes.push(0);
                postcard::from_bytes(&bytes)
            })
            .ok()
    }

    /// The conversation, once the transcript declared one that resumes.
    pub fn summary(&self) -> Option<&Summary> {
        matches!(self.identity, Some(Some(_))).then_some(&self.found)
    }

    /// Whether the transcript declared something that is not a resumable
    /// conversation, such as a subagent's, so nothing it adds can change that.
    fn settled_negative(&self) -> bool {
        matches!(self.identity, Some(None))
    }

    /// The conversation's ID, once declared as one that resumes.
    #[cfg(feature = "host")]
    pub(crate) fn conversation(&self) -> Option<&str> {
        self.identity.as_ref()?.as_ref().map(|(id, _)| id.as_str())
    }

    #[cfg(test)]
    pub(crate) fn for_test_with_title(title: String) -> Self {
        Self {
            summary_title: Some(title),
            ..Self::default()
        }
    }
}

/// Brings `previous` up to date with `path`, reading only what was appended
/// since when the file only grew. `None` means the scan was cancelled or the
/// file could not be read; an incomplete scan is never kept.
pub fn scan(
    provider: Provider,
    path: &Path,
    previous: Option<&Scan>,
    cancel: &AtomicBool,
) -> Option<Scan> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    // A transcript found not to be a resumable conversation is trusted to
    // stay one only while it still holds the bytes that decided it: one
    // rewritten in place may now hold a conversation.
    let mut scan = previous
        .filter(|previous| continues(&mut file, len, previous))
        .cloned()
        .unwrap_or_default();
    if scan.settled_negative() {
        return Some(scan);
    }
    if len >= UNCACHE_BYTES {
        read_uncached(&file);
    }
    file.seek(SeekFrom::Start(scan.offset)).ok()?;
    let mut reader = Records::new(provider, path, &mut scan);
    let position = reader.scan.offset;
    let settled = read_records(
        &mut file,
        &mut reader,
        (position, len),
        (READ_CHUNK, MAX_RECORD_BYTES),
        cancel,
        |reader| reader.scan.settled_negative(),
    )?;
    if !settled {
        reader.finish();
    }
    // An unfinished last record is read again, whole, next time; a settled
    // negative keeps where it was decided, so a later read can confirm it.
    scan.boundary = boundary(&mut file, &scan).unwrap_or(0);
    if !settled && len >= UNCACHE_BYTES {
        uncache(&file);
    }
    Some(scan)
}

/// A message as it was written, by the reader or by the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    pub by_reader: bool,
    pub text: String,
}

/// Where reading what was said in a transcript stopped, and in which file.
#[cfg(feature = "host")]
#[derive(Debug)]
pub(crate) struct Place {
    pub scan: Scan,
    pub inode: u64,
    pub modified_ms: i64,
}

#[cfg(feature = "host")]
impl Place {
    /// Whether what `file` says up to here was read. Another file in its
    /// place can differ anywhere, and so can one that was written to without
    /// growing.
    fn holds(&self, file: &mut std::fs::File, metadata: &std::fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        self.inode == metadata.ino()
            && (self.scan.offset < metadata.len()
                || crate::catalog::modified_ms(metadata) == Some(self.modified_ms))
            && continues(file, metadata.len(), &self.scan)
    }
}

/// What was said in the next stretch of a transcript.
#[cfg(feature = "host")]
#[derive(Debug)]
pub(crate) struct Stretch {
    /// Where it stopped, to go on from.
    pub place: Scan,
    /// The file as it was opened for this: later versions are still to be read.
    pub file: std::fs::Metadata,
    pub said: Vec<Said>,
    /// Whether it began at the start, so what was read before no longer counts.
    pub anew: bool,
    /// Whether nothing more is there to read.
    pub ended: bool,
}

/// Reads what was said in the transcript at `path` after `previous`, in about
/// `length` bytes of it, with the picker's rules for what is a message.
/// `None` means it was cancelled or the file could not be read.
#[cfg(feature = "host")]
pub(crate) fn listen(
    provider: Provider,
    path: &Path,
    previous: Option<&Place>,
    length: u64,
    cancel: &AtomicBool,
) -> Option<Stretch> {
    let mut file = std::fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    let len = metadata.len();
    let previous = previous.filter(|previous| previous.holds(&mut file, &metadata));
    let anew = previous.is_none();
    let mut scan = previous.map_or_else(Scan::default, |previous| previous.scan.clone());
    if scan.settled_negative() {
        return Some(Stretch {
            place: scan,
            file: metadata,
            said: Vec::new(),
            anew,
            ended: true,
        });
    }
    if len >= UNCACHE_SAID_BYTES {
        read_uncached(&file);
    }
    let from = scan.offset;
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut reader = Records::new(provider, path, &mut scan);
    reader.said = Some(Vec::new());
    let stopped = read_records(
        &mut file,
        &mut reader,
        (from, len),
        (READ_CHUNK, MAX_RECORD_BYTES),
        cancel,
        |reader| reader.scan.settled_negative() || reader.scan.offset - from >= length,
    )?;
    let said = reader.said.take().unwrap_or_default();
    // Only what going on needs: the excerpts are the picker's, and add up.
    let mut place = Scan {
        offset: scan.offset,
        identity: scan.identity,
        long_goal_asked: scan.long_goal_asked,
        ..Scan::default()
    };
    place.boundary = boundary(&mut file, &place)?;
    if len >= UNCACHE_SAID_BYTES {
        uncache(&file);
    }
    Some(Stretch {
        ended: !stopped || place.offset >= len || place.settled_negative(),
        place,
        file: metadata,
        said,
        anew,
    })
}

/// What [`read_records`] feeds.
pub(crate) trait Reader {
    fn record(&mut self, line: &[u8]);
    /// Every record before `offset` has been read or skipped.
    fn reached(&mut self, offset: u64);
}

/// Feeds `reader` each whole record of `file` from `position`, where the file
/// is positioned, up to `end`, `chunk` bytes at a time, telling it the offset
/// after each one.
/// A record longer than `longest` is skipped, and one cut off at `end` is
/// left for a later read. Answers whether `stop` ended the read early, or
/// `None` when `cancel` was set or the file could not be read.
pub(crate) fn read_records<R: Reader>(
    file: &mut std::fs::File,
    reader: &mut R,
    (mut position, end): (u64, u64),
    (chunk, longest): (usize, usize),
    cancel: &AtomicBool,
    mut stop: impl FnMut(&mut R) -> bool,
) -> Option<bool> {
    let mut buffer = vec![0; chunk.min(end.saturating_sub(position) as usize)];
    let mut pending = Vec::new();
    let mut oversized = false;
    let mut remaining = end.saturating_sub(position);
    while remaining > 0 {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let want = buffer.len().min(remaining as usize);
        let read = file.read(&mut buffer[..want]).ok()?;
        if read == 0 {
            break;
        }
        remaining -= read as u64;
        let mut start = 0;
        for newline in memchr::memchr_iter(b'\n', &buffer[..read]) {
            let piece = &buffer[start..newline];
            if !oversized && pending.len() + piece.len() <= longest {
                if pending.is_empty() {
                    reader.record(piece);
                } else {
                    pending.extend_from_slice(piece);
                    reader.record(&pending);
                }
            }
            pending.clear();
            oversized = false;
            position += (newline + 1 - start) as u64;
            reader.reached(position);
            start = newline + 1;
            if stop(reader) {
                return Some(true);
            }
        }
        let rest = &buffer[start..read];
        position += rest.len() as u64;
        if !oversized {
            if pending.len() + rest.len() <= longest {
                pending.extend_from_slice(rest);
            } else {
                pending = Vec::new();
                oversized = true;
            }
        }
    }
    Some(false)
}

/// How much of a transcript's opening [`first_prompt`] reads. The first
/// prompt usually ends within the first 15 KiB, after a session header,
/// injected instructions and a file snapshot. A conversation started by a
/// command can run a few agent turns first; the latest seen ended at 1.5 MiB.
/// One that starts later than this is left unnamed; one that starts before it
/// is read to its end, which a picture in it can put far past this.
pub const HEAD_BYTES: u64 = 2 << 20;
/// A head read's reads, small because its prompt is usually in the first.
const HEAD_CHUNK: usize = 64 << 10;

/// The first prompt of the conversation at `path` that `accept` takes, read
/// from the records that start in the first `limit` bytes and with the
/// picker's rules for what the user wrote. Reading stops at that prompt, so a
/// long history costs no more than a short one. `None` when no prompt in that
/// opening is accepted, the transcript is not a resumable conversation, the
/// read was cancelled or the file is missing, unreadable or a link.
pub fn first_prompt<T>(
    provider: Provider,
    path: &Path,
    limit: u64,
    cancel: &AtomicBool,
    mut accept: impl FnMut(&str) -> Option<T>,
) -> Option<T> {
    first_prompt_with_images(provider, path, limit, cancel, |prompt, _| accept(prompt))
}

pub(crate) fn first_prompt_with_images<T>(
    provider: Provider,
    path: &Path,
    limit: u64,
    cancel: &AtomicBool,
    mut accept: impl FnMut(&str, bool) -> Option<T>,
) -> Option<T> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    let mut scan = Scan::default();
    let mut reader = Records::new(provider, path, &mut scan);
    reader.newest_prompt = Some(None);
    let mut accepted = None;
    let end = limit.saturating_add(MAX_RECORD_BYTES as u64);
    read_records(
        &mut file,
        &mut reader,
        (0, metadata.len().min(end)),
        (HEAD_CHUNK, MAX_RECORD_BYTES),
        cancel,
        |reader| {
            if let Some((prompt, has_image)) = reader.newest_prompt.as_mut().and_then(Option::take)
            {
                accepted = accept(&prompt, has_image);
            }
            accepted.is_some() || reader.scan.settled_negative() || reader.scan.offset >= limit
        },
    )?;
    accepted
}

/// Whether `file` still holds what `previous` read, and possibly more.
fn continues(file: &mut std::fs::File, len: u64, previous: &Scan) -> bool {
    previous.offset <= len && boundary(file, previous).is_some_and(|hash| hash == previous.boundary)
}

/// A hash of the bytes of `file` that `scan` depends on. A growing
/// conversation is checked at its tail, which is cheap however long it gets;
/// a settled negative, decided by its first records and never read past them,
/// is checked whole, so a rewrite anywhere in them is read again.
fn boundary(file: &mut std::fs::File, scan: &Scan) -> Option<u64> {
    let start = if scan.settled_negative() {
        0
    } else {
        scan.offset.saturating_sub(BOUNDARY_BYTES)
    };
    hash_between(file, start, scan.offset)
}

/// A hash of the bytes just before `offset`, which confirms that a file read
/// that far only grew since.
#[cfg(feature = "host")]
pub(crate) fn tail_hash(file: &mut std::fs::File, offset: u64) -> Option<u64> {
    hash_between(file, offset.saturating_sub(BOUNDARY_BYTES), offset)
}

fn hash_between(file: &mut std::fs::File, start: u64, end: u64) -> Option<u64> {
    file.seek(SeekFrom::Start(start)).ok()?;
    let length = end - start;
    let mut bytes = file.by_ref().take(length);
    let mut buffer = [0; 8192];
    // FNV-1a: stable across builds, unlike the standard library's hasher.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut read = 0;
    loop {
        let count = bytes.read(&mut buffer).ok()?;
        if count == 0 {
            break;
        }
        read += count as u64;
        for &byte in &buffer[..count] {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    (read == length).then_some(hash)
}

/// Linux drops a large transcript's pages once it has been read.
#[cfg(target_os = "linux")]
pub(crate) fn read_uncached(_file: &std::fs::File) {}

/// Darwin cannot drop a file's cached pages after the fact, so a large
/// transcript is read without caching it instead. Advisory only. Unlike
/// Linux, which keeps the pages of a scan that settles as a negative partway
/// through, this cannot know in advance, so those reads go uncached too.
#[cfg(target_os = "macos")]
pub(crate) fn read_uncached(file: &std::fs::File) {
    use std::os::fd::AsRawFd;
    // SAFETY: F_NOCACHE takes an integer flag, on a descriptor this function
    // borrows.
    unsafe {
        libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1);
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn uncache(file: &std::fs::File) {
    uncache_range(file, 0, 0);
}

#[cfg(target_os = "linux")]
pub(crate) fn uncache_range(file: &std::fs::File, offset: u64, len: u64) {
    use std::os::fd::AsRawFd;
    let Ok(offset) = libc::off_t::try_from(offset) else {
        return;
    };
    let Ok(len) = libc::off_t::try_from(len) else {
        return;
    };
    // SAFETY: advisory only, on a descriptor this function borrows.
    unsafe {
        libc::posix_fadvise(file.as_raw_fd(), offset, len, libc::POSIX_FADV_DONTNEED);
    }
}

/// See [`read_uncached`]: Darwin read it without caching it.
#[cfg(target_os = "macos")]
pub(crate) fn uncache(_file: &std::fs::File) {}

/// See [`read_uncached`]: Darwin read it without caching it.
#[cfg(all(target_os = "macos", feature = "host"))]
pub(crate) fn uncache_range(_file: &std::fs::File, _offset: u64, _len: u64) {}

/// Reads records into a scan.
struct Records<'a> {
    provider: Provider,
    /// What Claude names the transcript by: the conversation's ID, in the
    /// folder named for the directory it resumes in.
    claude: Option<(Option<String>, String)>,
    /// What Muse names the session folder by, when its path is `<uuid>/session.jsonl`.
    muse_session: Option<String>,
    /// The last Muse `run_id` whose prompt was counted, so `started` and
    /// `user_prompt_display` for one run do not double-count.
    muse_prompt_run: Option<String>,
    scan: &'a mut Scan,
    /// The newest reply record, parsed only once the scan ends.
    reply: Option<Vec<u8>>,
    /// The whole text of the prompt the last record held, when a reader
    /// wants each prompt as it is found rather than only the excerpts.
    newest_prompt: Option<Option<(String, bool)>>,
    /// Every message as it was written, when a reader wants them all.
    said: Option<Vec<Said>>,
    finder: Finders,
}

/// A `"key":"value"` pair, written compactly, as Claude Code and Codex do,
/// or with a space after the colon, as other JSON writers do.
struct Field([memmem::Finder<'static>; 2]);

impl Field {
    fn new(key: &str, value: &str) -> Self {
        let finder = |separator: &str| {
            memmem::Finder::new(format!("\"{key}\"{separator}\"{value}\"").as_bytes()).into_owned()
        };
        Self([finder(":"), finder(": ")])
    }

    fn within(&self, line: &[u8]) -> bool {
        self.0.iter().any(|finder| finder.find(line).is_some())
    }
}

struct Finders {
    session_id: memmem::Finder<'static>,
    user: Field,
    assistant: Field,
    text: Field,
    queued: Field,
    tool_result: memmem::Finder<'static>,
    titles: [memmem::Finder<'static>; 3],
    title_types: [Field; 2],
    codex_meta: memmem::Finder<'static>,
    codex_context: memmem::Finder<'static>,
    codex_user: memmem::Finder<'static>,
    codex_old_user: memmem::Finder<'static>,
    codex_goal: memmem::Finder<'static>,
    codex_goal_update: memmem::Finder<'static>,
    codex_agent: memmem::Finder<'static>,
    codex_old_agent: memmem::Finder<'static>,
    codex_complete: memmem::Finder<'static>,
    omp_session: Field,
    omp_user: Field,
    omp_assistant: Field,
    omp_skill: Field,
    muse_meta: memmem::Finder<'static>,
    muse_intake: memmem::Finder<'static>,
    muse_name: memmem::Finder<'static>,
    muse_run: memmem::Finder<'static>,
    muse_retained: memmem::Finder<'static>,
}

impl Finders {
    fn new() -> Self {
        Self {
            session_id: memmem::Finder::new(b"\"sessionId\""),
            user: Field::new("type", "user"),
            assistant: Field::new("type", "assistant"),
            text: Field::new("type", "text"),
            queued: Field::new("type", "queued_command"),
            tool_result: memmem::Finder::new(b"\"tool_result\""),
            titles: [
                memmem::Finder::new(b"\"custom-title\""),
                memmem::Finder::new(b"\"ai-title\""),
                memmem::Finder::new(b"\"session_info\""),
            ],
            title_types: [Field::new("type", "title"), Field::new("type", "summary")],
            codex_meta: memmem::Finder::new(b"\"session_meta\""),
            codex_context: memmem::Finder::new(b"\"turn_context\""),
            codex_user: memmem::Finder::new(b"\"UserMessage\""),
            codex_old_user: memmem::Finder::new(b"\"user_message\""),
            codex_goal: memmem::Finder::new(br#"source=\"user_goal\""#),
            codex_goal_update: memmem::Finder::new(b"\"thread_goal_updated\""),
            codex_agent: memmem::Finder::new(b"\"AgentMessage\""),
            codex_old_agent: memmem::Finder::new(b"\"agent_message\""),
            codex_complete: memmem::Finder::new(b"\"task_complete\""),
            omp_session: Field::new("type", "session"),
            omp_user: Field::new("role", "user"),
            omp_assistant: Field::new("role", "assistant"),
            omp_skill: Field::new("customType", "skill-prompt"),
            muse_meta: memmem::Finder::new(b"\"runtime.session.metadata\""),
            muse_intake: memmem::Finder::new(b"\"session_start_intake"),
            muse_name: memmem::Finder::new(b"\"session.name.changed\""),
            muse_run: memmem::Finder::new(b"\"runtime.session\""),
            muse_retained: memmem::Finder::new(b"\"retained_frame\""),
        }
    }
}

impl Reader for Records<'_> {
    fn record(&mut self, line: &[u8]) {
        self.read(line);
    }

    fn reached(&mut self, offset: u64) {
        self.scan.offset = offset;
    }
}

impl<'a> Records<'a> {
    fn new(provider: Provider, path: &Path, scan: &'a mut Scan) -> Self {
        let name =
            |path: Option<&std::ffi::OsStr>| path.and_then(|name| name.to_str()).map(str::to_owned);
        let claude = (provider == Provider::Claude).then(|| {
            (
                name(path.file_stem()).filter(|id| valid_id(id)),
                name(path.parent().and_then(Path::file_name)).unwrap_or_default(),
            )
        });
        let muse_session = (provider == Provider::Muse)
            .then(|| name(path.parent().and_then(Path::file_name)).filter(|id| valid_id(id)))
            .flatten();
        Self {
            provider,
            claude,
            muse_session,
            muse_prompt_run: None,
            scan,
            reply: None,
            newest_prompt: None,
            said: None,
            finder: Finders::new(),
        }
    }

    fn read(&mut self, line: &[u8]) {
        let has = |finder: &memmem::Finder<'_>| finder.find(line).is_some();
        let declared = self.scan.identity.is_some();
        let titled = self.finder.titles.iter().any(&has)
            || self
                .finder
                .title_types
                .iter()
                .any(|field| field.within(line));
        match self.provider {
            Provider::Claude => {
                let queued = self.finder.queued.within(line);
                let user =
                    queued || self.finder.user.within(line) && !has(&self.finder.tool_result);
                let reply = self.finder.assistant.within(line) && self.finder.text.within(line);
                if reply && declared {
                    self.scan.found.replies += 1;
                    self.hear_claude(line);
                    let kept = self.reply.get_or_insert_default();
                    kept.clear();
                    kept.extend_from_slice(line);
                }
                if !(user || titled || !declared && has(&self.finder.session_id)) {
                    return;
                }
                let Ok(value) = serde_json::from_slice::<Value>(line) else {
                    return;
                };
                self.declare_claude(&value);
                if titled {
                    self.claude_title(&value);
                }
                if user {
                    self.claude_prompt(&value);
                }
            }
            Provider::Codex => {
                let meta = !declared && has(&self.finder.codex_meta);
                let context = has(&self.finder.codex_context);
                let prompt = has(&self.finder.codex_user)
                    || has(&self.finder.codex_old_user)
                    || has(&self.finder.codex_goal)
                    || self.scan.long_goal_asked && has(&self.finder.codex_goal_update);
                let agent = has(&self.finder.codex_agent) || has(&self.finder.codex_old_agent);
                let complete = has(&self.finder.codex_complete);
                if !(meta || context || prompt || agent || complete || titled) {
                    return;
                }
                let Ok(value) = serde_json::from_slice::<Value>(line) else {
                    return;
                };
                if meta && value["type"] == "session_meta" {
                    let header = &value["payload"];
                    // A subagent's rollout repeats its parent's history.
                    let subagent = header["source"].is_object();
                    self.scan.identity =
                        Some((!subagent).then(|| identity(header, "id")).flatten());
                    self.scan.found.branch = text(&header["git"]["branch"]);
                    return;
                }
                if !declared {
                    return;
                }
                self.codex(&value);
                if titled {
                    self.titles(&value);
                }
            }
            Provider::Omp => {
                let session = !declared && self.finder.omp_session.within(line);
                let prompt = self.finder.omp_user.within(line);
                let reply = self.finder.omp_assistant.within(line);
                let skill = self.finder.omp_skill.within(line);
                if !(session || prompt || reply || skill || titled) {
                    return;
                }
                let Ok(value) = serde_json::from_slice::<Value>(line) else {
                    return;
                };
                if session && value["type"] == "session" {
                    self.scan.identity = Some(identity(&value, "id"));
                    return;
                }
                if !declared || value["type"] != "message" {
                    if declared && titled {
                        self.titles(&value);
                    }
                    if declared && skill {
                        self.omp_skill(&value);
                    }
                    return;
                }
                let message = &value["message"];
                match message["role"].as_str() {
                    Some("user") => self.message(&message["content"]),
                    Some("assistant") => {
                        self.scan.found.replies += 1;
                        if self.said.is_some()
                            && let Some(reply) = content_text(&message["content"])
                        {
                            self.hear(false, &reply);
                        }
                        let kept = self.reply.get_or_insert_default();
                        kept.clear();
                        kept.extend_from_slice(line);
                        if let Some(model) = text(&message["model"]) {
                            self.scan.found.model = Some(model);
                        }
                    }
                    _ => {}
                }
            }
            Provider::Muse => {
                if !(has(&self.finder.muse_retained)
                    || has(&self.finder.muse_meta)
                    || has(&self.finder.muse_intake)
                    || has(&self.finder.muse_name)
                    || has(&self.finder.muse_run))
                {
                    return;
                }
                let Ok(value) = serde_json::from_slice::<Value>(line) else {
                    return;
                };
                if value["retained_frame"].is_string() {
                    for child in value["children"].as_array().into_iter().flatten() {
                        if let Some(record) = child["record_json"]
                            .as_str()
                            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                        {
                            self.muse(&record);
                        }
                    }
                } else {
                    self.muse(&value);
                }
            }
            // The catalog lists no transcript of other ACP providers to read.
            _ => {}
        }
    }

    /// A message that runs a skill is recorded as the whole skill, with what
    /// the reader typed told apart, which is what their chat shows of it.
    fn omp_skill(&mut self, record: &Value) {
        if record["type"] != "custom_message"
            || record["customType"] != "skill-prompt"
            || record["display"] == false
            || record["attribution"] == "agent"
        {
            return;
        }
        let details = &record["details"];
        let Some(name) = text(&details["name"]) else {
            return;
        };
        let typed = match details["prompt"].as_str() {
            Some(prompt) => prompt.to_owned(),
            None => match text(&details["args"]) {
                Some(asked) => format!("/skill:{name} {asked}"),
                None => format!("/skill:{name}"),
            },
        };
        self.message(&Value::String(typed));
    }

    fn muse(&mut self, value: &Value) {
        if value["record_type"] != "event" || value["stream"]["kind"] != "session" {
            return;
        }
        let Some(stream_id) = value["stream"]["id"].as_str().filter(|id| valid_id(id)) else {
            return;
        };
        if let Some(expected) = &self.muse_session
            && !stream_id.eq_ignore_ascii_case(expected)
        {
            return;
        }
        let payload = &value["payload"];
        match value["payload_type"].as_str() {
            Some("runtime.session.metadata") if payload["kind"] == "metadata" => {
                let record = &payload["record"];
                if self.scan.identity.is_none() {
                    let is_child = record["parent_session_id"]
                        .as_str()
                        .is_some_and(|parent| !parent.trim().is_empty());
                    if is_child {
                        self.scan.identity = Some(None);
                        return;
                    }
                    if let Some(dir) = record["workspace_root"]
                        .as_str()
                        .map(PathBuf::from)
                        .filter(|path| path.is_absolute())
                    {
                        self.scan.identity = Some(Some((stream_id.to_owned(), dir)));
                    }
                }
                if let Some(model) = text(&record["model_id"]) {
                    self.scan.found.model = Some(model);
                }
                if let Some(branch) = text(&record["git_branch"]) {
                    self.scan.found.branch = Some(branch);
                }
            }
            Some("runtime.session")
                if payload["kind"]
                    .as_str()
                    .is_some_and(|kind| kind.starts_with("session_start_intake")) =>
            {
                let meta = &payload["payload"]["session_metadata"];
                if self.scan.identity.is_none()
                    && let Some(dir) = meta["workspace_root"]
                        .as_str()
                        .map(PathBuf::from)
                        .filter(|path| path.is_absolute())
                {
                    self.scan.identity = Some(Some((stream_id.to_owned(), dir)));
                }
                if let Some(model) = text(&meta["model_id"]) {
                    self.scan.found.model = Some(model);
                }
            }
            Some("session.name.changed") if payload["source"] != "automatic" => {
                self.scan.custom = payload["new_name"]
                    .as_str()
                    .and_then(crate::workspace_model::channel_title)
                    .or_else(|| self.scan.custom.take());
            }
            Some("runtime.session") if payload["kind"] == "run" => {
                if self.scan.identity.is_none() {
                    return;
                }
                let event = &payload["event"];
                match event["kind"].as_str() {
                    Some("started" | "user_prompt_display") => {
                        let run_id = payload["run_id"].as_str();
                        if run_id.is_some() && self.muse_prompt_run.as_deref() == run_id {
                            return;
                        }
                        if let Some(prompt) = event["prompt"].as_str()
                            && let Some(cleaned) = clean_prompt(Provider::Muse, prompt)
                        {
                            self.muse_prompt_run = run_id.map(str::to_owned);
                            self.prompt(cleaned, false);
                        } else if self.scan.found.prompts == 0 && self.scan.found.task.is_none() {
                            self.scan.found.task = task(&event["prompt"]);
                        }
                    }
                    Some("assistant_message_committed") => {
                        if let Some(reply) = text(&event["text"]) {
                            self.scan.found.replies += 1;
                            self.hear(false, &reply);
                            self.scan.found.last_reply = Some(excerpt(&reply));
                        }
                    }
                    Some(
                        "model_request_configured"
                        | "provider_request_options_configured"
                        | "model_response_created"
                        | "model_completed",
                    ) => {
                        if let Some(model) =
                            text(&event["model"]).or_else(|| text(&event["model_id"]))
                        {
                            self.scan.found.model = Some(model);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// Claude resumes a conversation by the ID its file is named for, from
    /// the directory its folder is named for. A forked conversation's file
    /// opens with records copied from the one it was forked from, under that
    /// one's ID and directory, so neither is taken from its first record
    /// alone.
    fn declare_claude(&mut self, value: &Value) {
        // A title names the conversation; the directory it gives is where
        // the title was set, not one the conversation's own messages ran in.
        if value["isSidechain"] == true || title_record(value) {
            return;
        }
        let (Some(session), Some(cwd)) = (value["sessionId"].as_str(), value["cwd"].as_str())
        else {
            return;
        };
        let cwd = PathBuf::from(cwd);
        if !cwd.is_absolute() {
            return;
        }
        let file_id = self.claude.as_ref().and_then(|(id, _)| id.clone());
        let own = file_id.as_deref().is_none_or(|id| id == session);
        let directories = &mut self.scan.directories;
        if let Some(seen) = directories.iter_mut().find(|(seen, _)| *seen == cwd) {
            seen.1 |= own;
        } else if directories.len() < 8 {
            directories.push((cwd.clone(), own));
        }
        if self.scan.identity.is_none() {
            let id = file_id.unwrap_or_else(|| session.to_owned());
            self.scan.identity = Some(valid_id(&id).then_some((id, cwd)));
        }
    }

    /// Where a Claude conversation resumes: the directory its folder is
    /// named for, else the first one its own records ran in.
    fn claude_directory(&self) -> Option<PathBuf> {
        let folder = self.claude.as_ref().map(|(_, folder)| folder.as_str())?;
        let directories = &self.scan.directories;
        directories
            .iter()
            .find(|(directory, _)| names_folder(directory, folder))
            .or_else(|| directories.iter().find(|(_, own)| *own))
            .or_else(|| directories.first())
            .map(|(directory, _)| directory.clone())
    }

    /// A title record counts only for this conversation: not for another
    /// session's or directory's records, nor a subagent's.
    fn claude_title(&mut self, value: &Value) {
        let Some(Some((id, directory))) = &self.scan.identity else {
            return;
        };
        let directories = &self.scan.directories;
        if value["isSidechain"] == true
            || value
                .get("sessionId")
                .is_some_and(|session| session.as_str() != Some(id))
            || value.get("cwd").is_some_and(|cwd| {
                cwd.as_str().is_none_or(|cwd| {
                    Path::new(cwd) != directory
                        && !directories.iter().any(|(seen, _)| seen == Path::new(cwd))
                })
            })
        {
            return;
        }
        self.titles(value);
    }

    fn titles(&mut self, value: &Value) {
        let label = |key: &str| {
            value[key]
                .as_str()
                .and_then(crate::workspace_model::channel_title)
        };
        let scan = &mut *self.scan;
        match value["type"].as_str() {
            Some("custom-title") => scan.custom = label("customTitle").or(scan.custom.take()),
            Some("ai-title") => scan.generated = label("aiTitle").or(scan.generated.take()),
            Some("title") => scan.custom = label("title").or(scan.custom.take()),
            Some("session_info") => scan.custom = label("name").or(scan.custom.take()),
            Some("summary") => {
                scan.summary_title = label("summary").or(scan.summary_title.take());
            }
            _ => {}
        }
    }

    fn claude_prompt(&mut self, value: &Value) {
        let content = if value["type"] == "user" {
            &value["message"]["content"]
        } else if let Some(prompt) = crate::agent::claude::queued_prompt(value) {
            prompt
        } else {
            return;
        };
        if value["isMeta"] == true
            || value["isSidechain"] == true
            || value["isCompactSummary"] == true
            || self.scan.identity.as_ref().is_none_or(Option::is_none)
        {
            return;
        }
        if let Some(branch) = text(&value["gitBranch"]) {
            self.scan.found.branch = Some(branch);
        }
        self.message(content);
    }

    fn codex(&mut self, value: &Value) {
        let payload = &value["payload"];
        match (value["type"].as_str(), payload["type"].as_str()) {
            (Some("turn_context"), _) => {
                if let Some(model) = text(&payload["model"]) {
                    self.scan.found.model = Some(model);
                }
            }
            (Some("event_msg"), Some("item_completed")) => {
                let item = &payload["item"];
                match item["type"].as_str() {
                    Some("UserMessage") => self.message(&item["content"]),
                    Some("AgentMessage") => {
                        self.scan.found.replies += 1;
                        if let Some(reply) = content_text(&item["content"]) {
                            self.hear(false, &reply);
                            self.scan.found.last_reply = Some(excerpt(&reply));
                        }
                    }
                    _ => {}
                }
            }
            // Earlier Codex versions report messages as events of their own.
            (Some("event_msg"), Some("user_message")) => self.message(&payload["message"]),
            // A goal the user set is recorded only as a message to the model.
            (Some("response_item"), Some("message")) if payload["role"] == "user" => {
                match content_text(&payload["content"])
                    .as_deref()
                    .and_then(goal_record)
                {
                    Some(GoalRecord::Asked(goal)) => self.prompt(goal, false),
                    Some(GoalRecord::AskedLong) => self.scan.long_goal_asked = true,
                    Some(GoalRecord::Hidden) | None => {}
                }
            }
            (Some("event_msg"), Some("thread_goal_updated")) if self.scan.long_goal_asked => {
                if let Some(goal) = long_goal(payload) {
                    self.scan.long_goal_asked = false;
                    self.prompt(goal, false);
                }
            }
            (Some("event_msg"), Some("agent_message")) => {
                self.scan.found.replies += 1;
                if let Some(reply) = text(&payload["message"]) {
                    self.hear(false, &reply);
                    self.scan.found.last_reply = Some(excerpt(&reply));
                }
            }
            (Some("event_msg"), Some("task_complete")) => {
                if let Some(reply) = text(&payload["last_agent_message"]) {
                    self.scan.found.last_reply = Some(excerpt(&reply));
                }
            }
            _ => {}
        }
    }

    fn hear(&mut self, by_reader: bool, text: &str) {
        if let Some(said) = &mut self.said {
            said.push(Said {
                by_reader,
                text: text.trim().to_owned(),
            });
        }
    }

    /// Hears the reply in `line`, unless it is a subagent's or only says that
    /// the provider could not answer.
    fn hear_claude(&mut self, line: &[u8]) {
        if self.said.is_none() {
            return;
        }
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        if value["type"] == "assistant"
            && value["isSidechain"] != true
            && value["isApiErrorMessage"] != true
            && let Some(reply) = content_text(&value["message"]["content"])
        {
            self.hear(false, &reply);
        }
    }

    /// Reads a message recorded as the user's: what the reader wrote or, before
    /// they wrote anything, the task of the session that started this one.
    fn message(&mut self, content: &Value) {
        if let Some(prompt) =
            content_text(content).and_then(|text| clean_prompt(self.provider, &text))
        {
            self.prompt(prompt, contains_image(content));
        } else if self.scan.found.prompts == 0 && self.scan.found.task.is_none() {
            self.scan.found.task = task(content);
        }
    }

    fn prompt(&mut self, prompt: String, has_image: bool) {
        self.hear(true, &prompt);
        if let Some(newest) = &mut self.newest_prompt {
            *newest = Some((prompt.clone(), has_image));
        }
        let found = &mut self.scan.found;
        found.prompts += 1;
        let excerpt = excerpt(&prompt);
        if found.first_prompt.is_none() {
            found.first_prompt = Some(excerpt.clone());
        }
        crate::workspace_model::title_from_next_request(&mut found.request, &prompt, has_image);
        let room = ASKED_CHARS.saturating_sub(found.asked.chars().count());
        if room > 0 {
            if !found.asked.is_empty() {
                found.asked.push('\n');
            }
            // A prompt to a line, so that a search tells them apart.
            let mut prompt = prompt.split_whitespace();
            let first = prompt.next().unwrap_or_default().chars();
            let rest = prompt.flat_map(|word| std::iter::once(' ').chain(word.chars()));
            found.asked.extend(first.chain(rest).take(room.min(240)));
        }
        found.last_prompt = Some(excerpt);
    }

    fn finish(self) {
        if let Some(directory) = self.claude_directory()
            && let Some(Some((_, declared))) = &mut self.scan.identity
        {
            *declared = directory;
        }
        if let Some(line) = self.reply
            && let Ok(value) = serde_json::from_slice::<Value>(&line)
        {
            let message = &value["message"];
            if let Some(reply) = content_text(&message["content"]) {
                self.scan.found.last_reply = Some(excerpt(&reply));
            }
            if let Some(model) = text(&message["model"]) {
                self.scan.found.model = Some(model);
            }
        }
        let scan = &mut *self.scan;
        if let Some(Some((id, directory))) = &scan.identity {
            scan.found.id.clone_from(id);
            scan.found.directory.clone_from(directory);
        }
        scan.found.name = scan
            .custom
            .clone()
            .or_else(|| scan.generated.clone())
            .or_else(|| scan.summary_title.clone());
    }
}

fn title_record(value: &Value) -> bool {
    matches!(
        value["type"].as_str(),
        Some("custom-title" | "ai-title" | "title" | "session_info" | "summary")
    )
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn valid_id(id: &str) -> bool {
    id.len() == 36 && uuid::Uuid::parse_str(id).is_ok()
}

/// Whether Claude keeps the conversations of `directory` in `folder`: its
/// path with everything but ASCII letters and digits replaced, and a long
/// one cut short and told apart by a suffix.
fn names_folder(directory: &Path, folder: &str) -> bool {
    let Some(directory) = directory.to_str() else {
        return false;
    };
    let named: String = directory
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    if named.len() <= 200 {
        return named == folder;
    }
    folder
        .strip_prefix(&named[..200])
        .is_some_and(|rest| rest.starts_with('-'))
}

fn identity(header: &Value, key: &str) -> Option<(String, PathBuf)> {
    let id = header[key].as_str()?;
    if !valid_id(id) {
        return None;
    }
    let directory = PathBuf::from(header["cwd"].as_str()?);
    directory.is_absolute().then(|| (id.to_owned(), directory))
}

/// The text parts of a message's content, which is either text or a list of
/// typed parts. Parts that are only provider or tool context are left out.
fn contains_image(content: &Value) -> bool {
    content.as_array().is_some_and(|parts| {
        parts.iter().take(32).any(|part| {
            matches!(
                part["type"].as_str(),
                Some("image" | "input_image" | "InputImage")
            )
        })
    })
}

fn content_text(content: &Value) -> Option<String> {
    if let Some(text) = content.as_str() {
        return Some(text.to_owned());
    }
    let mut joined = String::new();
    for part in content.as_array()?.iter().take(32) {
        if !matches!(
            part["type"].as_str(),
            Some("text" | "Text" | "input_text" | "output_text")
        ) {
            continue;
        }
        let Some(text) = part["text"].as_str() else {
            continue;
        };
        // Told by its end, which the cut below takes from a long one.
        if harness::opens(text) || crate::agent_execution::mailbox::looks_like_delivery(text.trim())
        {
            continue;
        }
        if !joined.is_empty() {
            joined.push('\n');
        }
        joined.push_str(&text[..text.floor_char_boundary(text.len().min(PART_BYTES))]);
    }
    (!joined.trim().is_empty()).then_some(joined)
}

/// The task that a message from the session that started this one gives.
fn task(content: &Value) -> Option<Task> {
    let parts = content.as_array().into_iter().flatten().take(32);
    content
        .as_str()
        .into_iter()
        .chain(parts.filter_map(|part| part["text"].as_str()))
        .find_map(|text| {
            crate::agent_execution::mailbox::looks_like_owners(without_reminders(text).trim())
        })
        .map(|message| Task {
            from: message.from,
            text: excerpt(&message.body),
        })
}

/// `text` without the reminders that may be wrapped around or inside it.
fn without_reminders(text: &str) -> String {
    let mut text = text.to_owned();
    while let Some(start) = text.find("<system-reminder>") {
        let end = text[start..]
            .find("</system-reminder>")
            .map_or(text.len(), |end| start + end + "</system-reminder>".len());
        text.replace_range(start..end, "");
    }
    text
}

/// What the user wrote, without the context wrapped around it, or `None`
/// for a message that is only context or that another session sent.
pub fn clean_prompt(provider: Provider, text: &str) -> Option<String> {
    let text = without_reminders(text);
    let trimmed = text.trim();
    if trimmed.is_empty()
        || harness::opens(trimmed)
        // cagents gave the conversation another session's message as a prompt.
        || crate::agent_execution::mailbox::looks_like_delivery(trimmed)
    {
        return None;
    }
    if provider == Provider::Claude && trimmed.contains("<command-name>") {
        // A command with what it was asked to do, or nothing for one that
        // asks nothing, such as `/clear`.
        let element = |name: &str| {
            let open = format!("<{name}>");
            let start = trimmed.find(&open)? + open.len();
            let end = start + trimmed[start..].find(&format!("</{name}>"))?;
            Some(trimmed[start..end].trim())
        };
        let command = element("command-name").unwrap_or_default();
        let arguments = element("command-args").unwrap_or_default();
        return (!arguments.is_empty()).then(|| format!("{command} {arguments}"));
    }
    if trimmed.starts_with("<command-") {
        return None;
    }
    Some(trimmed.to_owned())
}

/// A bounded excerpt: the first [`EXCERPT_CHARS`] characters, and one more
/// when the text runs on, so the picker can tell a cut excerpt by its length
/// and fade it out rather than end it on an ellipsis.
fn excerpt(text: &str) -> String {
    text.trim().chars().take(EXCERPT_CHARS + 1).collect()
}

/// `excerpt` as the picker shows it, and the most characters it shows.
///
/// Catalogs saved before excerpts kept the character past the budget hold a
/// cut one as the budget less one, ending with an ellipsis. It is shown
/// without the ellipsis, held to a budget it runs past, so it fades the same.
pub fn shown_excerpt(excerpt: &str) -> (&str, usize) {
    match excerpt.strip_suffix('…') {
        Some(cut) if cut.chars().count() == EXCERPT_CHARS - 1 => (cut, EXCERPT_CHARS - 2),
        _ => (excerpt, EXCERPT_CHARS),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    const ID: &str = "f0e49307-af96-4edd-b23f-60b185fe4fea";

    /// A cut excerpt carries no ellipsis of its own: it runs one character
    /// past the budget the picker holds it to, so the picker fades it. One
    /// saved with an ellipsis by an earlier run is shown the same way.
    #[test]
    fn a_cut_excerpt_runs_past_its_budget_instead_of_ending_on_an_ellipsis() {
        let short = excerpt("  Fix the flaky test  ");
        assert_eq!(shown_excerpt(&short), ("Fix the flaky test", EXCERPT_CHARS));
        let long = excerpt(&"word ".repeat(EXCERPT_CHARS));
        assert!(!long.contains('…'));
        let (shown, limit) = shown_excerpt(&long);
        assert_eq!(limit, EXCERPT_CHARS);
        assert!(shown.chars().count() > limit);
        let legacy = format!("{}…", "a".repeat(EXCERPT_CHARS - 1));
        let (shown, limit) = shown_excerpt(&legacy);
        assert_eq!(shown, "a".repeat(EXCERPT_CHARS - 1));
        assert!(shown.chars().count() > limit);
        // Text that merely ends with an ellipsis keeps it.
        assert_eq!(
            shown_excerpt("Wait for it…"),
            ("Wait for it…", EXCERPT_CHARS)
        );
    }

    fn write(path: &Path, records: &[Value]) {
        let mut file = std::fs::File::options()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        for record in records {
            writeln!(file, "{record}").unwrap();
        }
    }

    fn read(provider: Provider, path: &Path, previous: Option<&Scan>) -> Scan {
        scan(provider, path, previous, &AtomicBool::new(false)).unwrap()
    }

    fn claude_user(text: Value) -> Value {
        json!({"type":"user","sessionId":ID,"cwd":"/work/api","gitBranch":"fix-auth","message":{"role":"user","content":text}})
    }

    fn claude_reply(text: &str) -> Value {
        json!({"type":"assistant","sessionId":ID,"cwd":"/work/api","message":{"model":"claude-sonnet-4-5","role":"assistant","content":[{"type":"text","text":text}]}})
    }

    /// The preview names what the user asked and what came back, without the
    /// reminders, skill text, command output and tool results around it.
    #[test]
    fn a_claude_transcript_summarizes_what_the_user_wrote() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("t.jsonl");
        write(
            &path,
            &[
                json!({"type":"queue-operation","sessionId":ID}),
                claude_user(json!(
                    "<system-reminder>\nThe user opened a file.\n</system-reminder>"
                )),
                claude_user(json!(
                    "Caveat: The messages below were generated by the user while running local commands."
                )),
                claude_user(json!(
                    "<command-name>/clear</command-name>\n<command-message>clear</command-message>\n<command-args></command-args>"
                )),
                claude_user(
                    json!([{"type":"text","text":"<system-reminder>ctx</system-reminder>"},{"type":"text","text":"Fix the token refresh race"}]),
                ),
                json!({"type":"user","sessionId":ID,"cwd":"/work/api","message":{"content":[{"type":"tool_result","content":"log"}]}}),
                claude_reply("I traced it to the retry path."),
                json!({"type":"user","isSidechain":true,"sessionId":ID,"cwd":"/work/api","message":{"content":"Subagent work"}}),
                claude_user(json!("Base directory for this skill: /skills/x\n\n# Skill")),
                claude_user(json!("Add a regression test too")),
                claude_reply("Done; the test fails before the fix."),
            ],
        );
        let scan = read(Provider::Claude, &path, None);
        let summary = scan.summary().unwrap();
        assert_eq!(summary.id, ID);
        assert_eq!(summary.directory, Path::new("/work/api"));
        assert_eq!(summary.branch.as_deref(), Some("fix-auth"));
        assert_eq!(summary.model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(
            summary.first_prompt.as_deref(),
            Some("Fix the token refresh race")
        );
        assert_eq!(
            summary.last_prompt.as_deref(),
            Some("Add a regression test too")
        );
        assert_eq!(
            summary.last_reply.as_deref(),
            Some("Done; the test fails before the fix.")
        );
        assert_eq!((summary.prompts, summary.replies), (2, 2));
        assert_eq!(
            summary.title().as_deref(),
            Some("Fix the token refresh race")
        );
    }

    /// Claude Code records a message steered into a running turn as an
    /// attachment, in the same shape as a peer's and its own.
    #[test]
    fn a_message_steered_into_a_claude_turn_is_the_users() {
        let queued = |origin: &str, prompt: Value| {
            json!({"type":"attachment","sessionId":ID,"cwd":"/work/api","gitBranch":"fix-auth","attachment":{
                "type":"queued_command","commandMode":"prompt","origin":{"kind":origin},"prompt":prompt}})
        };
        let mut subagent = queued("human", json!("Subagent work"));
        subagent["isSidechain"] = json!(true);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("t.jsonl");
        write(
            &path,
            &[
                claude_user(json!("Fix the token refresh race")),
                claude_reply("I traced it to the retry path."),
                queued("human", json!("Leave the clock alone")),
                queued(
                    "human",
                    json!([{"type":"text","text":"Match this log"},{"type":"image","source":{}}]),
                ),
                queued("peer", json!("The build is green")),
                subagent,
                claude_reply("Done; the test fails before the fix."),
            ],
        );
        let scan = read(Provider::Claude, &path, None);
        let summary = scan.summary().unwrap();
        assert_eq!((summary.prompts, summary.replies), (3, 2));
        assert_eq!(summary.last_prompt.as_deref(), Some("Match this log"));
        assert_eq!(
            summary.asked,
            "Fix the token refresh race\nLeave the clock alone\nMatch this log"
        );
    }

    /// Claude Code saves what cagents delivers from other sessions like what
    /// the user types, whether it began a turn or was steered into one.
    #[test]
    fn a_message_from_another_session_is_not_the_users() {
        let report = "[cagents message from Builder (1a2b3c4d)]\nThe release is blocked\n[Reply in a shell: cagents reply 5e6f7a8b \"…\"]";
        let owner = "[cagents task from Builder (1a2b3c4d)]\nCheck the release\n[Your final answer goes to them]";
        let long = report.replace("release", &"release ".repeat(8 * 1024));
        let mut quoted = report.to_owned();
        quoted.push_str("\nWhat does this mean?");
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("t.jsonl");
        write(
            &path,
            &[
                claude_user(json!(report)),
                claude_reply("Noted."),
                claude_user(json!("Fix the token refresh race")),
                json!({"type":"attachment","sessionId":ID,"cwd":"/work/api","attachment":{
                    "type":"queued_command","commandMode":"prompt","origin":{"kind":"human"},"prompt":report}}),
                claude_reply("Done."),
                claude_user(json!(owner)),
                claude_user(json!([{"type":"text","text":long}])),
            ],
        );
        let scan = read(Provider::Claude, &path, None);
        let summary = scan.summary().unwrap();
        assert_eq!((summary.prompts, summary.replies), (1, 2));
        assert_eq!(summary.asked, "Fix the token refresh race");
        assert_eq!(summary.first_prompt, summary.last_prompt);
        assert_eq!(
            clean_prompt(Provider::Codex, &quoted).as_deref(),
            Some(quoted.as_str()),
            "the user wrote on below what they pasted"
        );
    }

    const TASK: &str = "[cagents task from session 1a2b3c4d \"coordinator\"]\nPort the config parser\n\nKeep the old names.\n[Your final answer goes to them]";
    /// As earlier versions worded it, which saved conversations keep.
    const EARLIER_TASK: &str = "[cagents message from session 1a2b3c4d \"coordinator\"; it started you as its agent]\nPort the config parser\n\nKeep the old names.\n[Your final answer this turn is the result they read]";

    /// An agent's task comes from the session that started it, whichever
    /// provider keeps it. It names the conversation and is never the reader's.
    #[test]
    fn a_task_from_the_session_that_started_it_names_the_conversation() {
        let meta =
            json!({"type":"session_meta","payload":{"id":ID,"cwd":"/work/api","source":"cli"}});
        let sealed = TASK.replace(
            "to them]",
            "to them · seal 0123456789abcdef0123456789abcdef]",
        );
        for (provider, records) in [
            (Provider::Claude, vec![claude_user(json!(TASK))]),
            (Provider::Claude, vec![claude_user(json!(sealed))]),
            (Provider::Claude, vec![claude_user(json!(EARLIER_TASK))]),
            (
                Provider::Claude,
                vec![claude_user(json!([
                    {"type":"text","text":"<system-reminder>ctx</system-reminder>"},
                    {"type":"text","text":TASK}]))],
            ),
            (
                Provider::Codex,
                vec![
                    meta.clone(),
                    json!({"type":"event_msg","payload":{"type":"item_completed","item":{
                        "type":"UserMessage","content":[{"type":"text","text":TASK}]}}}),
                ],
            ),
            (
                Provider::Codex,
                vec![
                    meta,
                    json!({"type":"event_msg","payload":{"type":"user_message","message":TASK}}),
                ],
            ),
            (
                Provider::Omp,
                vec![
                    json!({"type":"session","id":ID,"cwd":"/work/api"}),
                    json!({"type":"message","message":{"role":"user","content":[
                        {"type":"text","text":TASK}]}}),
                ],
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("t.jsonl");
            write(&path, &records);
            let scan = read(provider, &path, None);
            let summary = scan.summary().unwrap();
            assert_eq!(summary.title().as_deref(), Some("Port the config parser"));
            assert_eq!(
                summary.task,
                Some(Task {
                    from: "coordinator".into(),
                    text: "Port the config parser\n\nKeep the old names.".into(),
                })
            );
            assert_eq!(
                (&summary.first_prompt, &summary.last_prompt, summary.prompts),
                (&None, &None, 0)
            );
            assert_eq!(summary.asked, "");
            assert_eq!(summary.messages(), 1);
        }
    }

    /// Only the first is the task, and what the reader writes afterwards names
    /// the conversation as it names its chat.
    #[test]
    fn a_task_stays_beside_what_the_reader_writes_later() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("t.jsonl");
        write(
            &path,
            &[claude_user(json!(TASK)), claude_reply("Which names?")],
        );
        let first = read(Provider::Claude, &path, None);
        // As the catalog keeps it until the transcript grows.
        let kept: Scan = postcard::from_bytes(&postcard::to_stdvec(&first).unwrap()).unwrap();
        write(
            &path,
            &[
                claude_user(json!(TASK.replace("Port the", "Now test the"))),
                claude_user(json!("Rename the login fields as well")),
                claude_reply("Done."),
            ],
        );
        let scan = read(Provider::Claude, &path, Some(&kept));
        let summary = scan.summary().unwrap();
        assert!(
            summary
                .task
                .as_ref()
                .unwrap()
                .text
                .starts_with("Port the config parser")
        );
        assert_eq!(
            summary.first_prompt.as_deref(),
            Some("Rename the login fields as well")
        );
        assert_eq!(
            summary.title().as_deref(),
            Some("Rename the login fields as well")
        );
        assert_eq!((summary.prompts, summary.messages()), (1, 4));
    }

    /// A conversation the reader opened was not started with what a session
    /// sent it later, nor is any other session's message a task.
    #[test]
    fn only_the_session_that_started_it_gives_a_conversation_its_task() {
        let mail = "[cagents message from session 1a2b3c4d \"Builder\"]\nThe release is blocked\n[Reply in a shell: cagents reply 5e6f7a8b \"…\"]";
        for records in [
            [
                claude_user(json!("Fix the token refresh race")),
                claude_user(json!(TASK)),
            ],
            [claude_user(json!(mail)), claude_reply("Noted.")],
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("t.jsonl");
            write(&path, &records);
            let scan = read(Provider::Claude, &path, None);
            assert_eq!(scan.summary().unwrap().task, None);
        }
    }

    /// What the message store keeps of a transcript, as versions before there
    /// were tasks saved it and as they read what this one saves.
    #[cfg(feature = "host")]
    #[test]
    fn a_place_from_before_tasks_is_gone_on_from() {
        let mut before = vec![42, 7, 1, 1, 36];
        before.extend_from_slice(ID.as_bytes());
        before.extend_from_slice(b"\x05/work");
        // Three titles, the directories and whether a goal was asked for, then
        // the summary: twelve fields, all of them empty.
        before.extend_from_slice(&[0; 5]);
        before.extend_from_slice(&[0; 12]);
        let read = Scan::from_saved(before.clone()).unwrap();
        assert_eq!((read.offset, read.boundary), (42, 7));
        assert_eq!(read.conversation(), Some(ID));
        assert_eq!(read.found, Summary::default());

        // An earlier version stops at its own last field.
        let now = postcard::to_stdvec(&read).unwrap();
        assert_eq!(now.strip_suffix(&[0]), Some(before.as_slice()));

        assert!(Scan::from_saved(before[..before.len() - 1].to_vec()).is_none());
    }

    /// A device's daemon and a window of another version tell each other of a
    /// conversation in the JSON of the listing.
    #[test]
    fn a_summary_is_read_by_and_from_versions_without_tasks() {
        const BEFORE: &str = r#"{"id":"f0e49307-af96-4edd-b23f-60b185fe4fea","directory":"/work/api","branch":"fix-auth","model":null,"name":null,"first_prompt":"Fix it","request":"Fix it","last_prompt":"Fix it","last_reply":"Done.","prompts":1,"replies":1,"asked":"Fix it"}"#;
        /// What such a version reads.
        #[derive(Serialize, Deserialize)]
        struct Earlier {
            id: String,
            directory: PathBuf,
            branch: Option<String>,
            model: Option<String>,
            name: Option<String>,
            first_prompt: Option<String>,
            #[serde(default)]
            request: Option<String>,
            last_prompt: Option<String>,
            last_reply: Option<String>,
            prompts: u32,
            replies: u32,
            asked: String,
        }
        let mut summary: Summary = serde_json::from_str(BEFORE).unwrap();
        assert_eq!(summary.task, None);
        assert_eq!((summary.id.as_str(), summary.messages()), (ID, 2));

        summary.task = Some(Task {
            from: "coordinator".into(),
            text: "Port the config parser".into(),
        });
        let sent = serde_json::to_string(&summary).unwrap();
        assert!(sent.ends_with(
            r#","asked":"Fix it","task":{"from":"coordinator","text":"Port the config parser"}}"#
        ));
        let earlier: Earlier = serde_json::from_str(&sent).unwrap();
        assert_eq!(serde_json::to_string(&earlier).unwrap(), BEFORE);
    }

    /// The head read stops at the first prompt `accept` takes, passing over
    /// context and prompts it refuses, and reads nothing past its limit.
    #[test]
    fn a_head_read_stops_at_the_first_accepted_prompt() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(format!("{ID}.jsonl"));
        write(
            &path,
            &[
                claude_user(json!("<system-reminder>ctx</system-reminder>")),
                claude_user(json!("hi")),
                claude_user(json!("Fix the token refresh race")),
                claude_user(json!("Add a regression test too")),
            ],
        );
        let mut offered = Vec::new();
        let first = first_prompt(
            Provider::Claude,
            &path,
            HEAD_BYTES,
            &AtomicBool::new(false),
            |prompt| {
                offered.push(prompt.to_owned());
                (prompt != "hi").then(|| prompt.to_owned())
            },
        );
        assert_eq!(first.as_deref(), Some("Fix the token refresh race"));
        assert_eq!(offered, ["hi", "Fix the token refresh race"]);
        let second = std::fs::read(&path).unwrap();
        let limit = second.iter().position(|&byte| byte == b'\n').unwrap() as u64 + 1;
        assert_eq!(
            first_prompt(
                Provider::Claude,
                &path,
                limit,
                &AtomicBool::new(false),
                |prompt| Some(prompt.to_owned())
            ),
            None,
            "the first record holds only context"
        );
        assert_eq!(
            first_prompt(
                Provider::Claude,
                &path,
                HEAD_BYTES,
                &AtomicBool::new(true),
                |prompt| Some(prompt.to_owned())
            ),
            None,
            "cancelled"
        );
    }

    /// A transcript written by a JSON writer that spaces its pairs reads the
    /// same as Claude Code's compact one.
    #[test]
    fn a_spaced_transcript_reads_like_a_compact_one() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("t.jsonl");
        std::fs::write(
            &path,
            format!(
                concat!(
                    r#"{{"type": "user", "sessionId": "{id}", "cwd": "/work/api", "message": {{"role": "user", "content": "Fix the token refresh race"}}}}"#,
                    "\n",
                    r#"{{"type": "assistant", "sessionId": "{id}", "cwd": "/work/api", "message": {{"model": "m", "role": "assistant", "content": [{{"type": "text", "text": "Fixed"}}]}}}}"#,
                    "\n",
                    r#"{{"type": "summary", "summary": "Token refresh", "leafUuid": "x"}}"#,
                    "\n",
                ),
                id = ID
            ),
        )
        .unwrap();
        let scan = read(Provider::Claude, &path, None);
        let summary = scan.summary().unwrap();
        assert_eq!((summary.prompts, summary.replies), (1, 1));
        assert_eq!(summary.last_reply.as_deref(), Some("Fixed"));
        assert_eq!(summary.name.as_deref(), Some("Token refresh"));
    }

    #[test]
    fn an_oh_my_pi_session_summarizes_its_messages() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("t.jsonl");
        write(
            &path,
            &[
                json!({"type":"session","id":ID,"cwd":"/work/api"}),
                json!({"type":"message","message":{"role":"user","content":"Restore me"}}),
                json!({"type":"message","message":{"role":"assistant","model":"m","content":[{"type":"text","text":"Restored"}]}}),
            ],
        );
        let scan = read(Provider::Omp, &path, None);
        let summary = scan.summary().unwrap();
        assert_eq!(summary.directory, Path::new("/work/api"));
        assert_eq!((summary.prompts, summary.replies), (1, 1));
        assert_eq!(summary.first_prompt.as_deref(), Some("Restore me"));
        assert_eq!(summary.last_reply.as_deref(), Some("Restored"));
        assert_eq!(summary.title().as_deref(), Some("Restore me"));
    }

    #[test]
    fn an_oh_my_pi_skill_the_reader_ran_is_what_they_typed() {
        let skill = |details: Value| {
            json!({"type":"custom_message","customType":"skill-prompt","display":true,
                "attribution":"user","content":"# The whole skill","details":details})
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("t.jsonl");
        let mut records = vec![
            json!({"type":"session","id":ID,"cwd":"/work/api"}),
            skill(json!({"name":"review","path":"/s","args":"the config parser"})),
            json!({"type":"message","message":{"role":"assistant","model":"m","content":[{"type":"text","text":"Reviewed"}]}}),
            skill(json!({"name":"review","prompt":"Now /skill:review the lexer"})),
            skill(json!({"name":"tidy"})),
        ];
        let mut agents = skill(json!({"name":"review","args":"hidden"}));
        agents["attribution"] = "agent".into();
        records.push(agents);
        records.push(
            json!({"type":"custom_message","customType":"mine","display":true,
            "content":"hidden"}),
        );
        write(&path, &records);
        let scan = read(Provider::Omp, &path, None);
        let summary = scan.summary().unwrap();
        assert_eq!((summary.prompts, summary.replies), (3, 1));
        assert_eq!(
            summary.first_prompt.as_deref(),
            Some("/skill:review the config parser")
        );
        assert_eq!(
            summary.asked,
            "/skill:review the config parser\nNow /skill:review the lexer\n/skill:tidy"
        );
        assert!(summary.title().is_some());
    }

    /// A grown transcript is read from where the last scan stopped, and a
    /// rewritten one from its start.
    #[test]
    fn a_grown_transcript_is_read_from_where_its_scan_stopped() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("t.jsonl");
        write(
            &path,
            &[
                claude_user(json!("First question")),
                claude_reply("First answer"),
            ],
        );
        let first = read(Provider::Claude, &path, None);
        let offset = first.offset;
        assert_eq!(offset, std::fs::metadata(&path).unwrap().len());
        // An unfinished record is not counted until it is whole.
        std::fs::File::options()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(br#"{"type":"user","sessionId":"#)
            .unwrap();
        let partial = read(Provider::Claude, &path, Some(&first));
        assert_eq!(partial.offset, offset);
        assert_eq!(partial.summary().unwrap().prompts, 1);
        std::fs::write(
            &path,
            std::fs::read_to_string(&path).unwrap()[..offset as usize].to_owned()
                + &format!(
                    "{}\n{}\n",
                    claude_user(json!("Second question")),
                    json!({"type":"custom-title","sessionId":ID,"customTitle":"Auth race"})
                ),
        )
        .unwrap();
        let grown = read(Provider::Claude, &path, Some(&partial));
        let summary = grown.summary().unwrap();
        assert_eq!(summary.prompts, 2);
        assert_eq!(summary.first_prompt.as_deref(), Some("First question"));
        assert_eq!(summary.last_prompt.as_deref(), Some("Second question"));
        assert_eq!(summary.last_reply.as_deref(), Some("First answer"));
        assert_eq!(summary.title().as_deref(), Some("Auth race"));
        // A rewrite changes the bytes the scan stopped after.
        std::fs::write(
            &path,
            format!("{}\n", claude_user(json!("Replaced history"))),
        )
        .unwrap();
        std::fs::File::options()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&vec![b' '; grown.offset as usize])
            .unwrap();
        let rewritten = read(Provider::Claude, &path, Some(&grown));
        let summary = rewritten.summary().unwrap();
        assert_eq!(summary.prompts, 1);
        assert_eq!(summary.first_prompt.as_deref(), Some("Replaced history"));
        assert_eq!(summary.name, None);
    }

    #[test]
    fn a_codex_goal_the_user_set_is_a_prompt() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rollout.jsonl");
        let note = |source: &str, body: &str| {
            let text = format!(
                "<codex_internal_context source=\"{source}\">\n{body}\n</codex_internal_context>"
            );
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}})
        };
        let updated = |objective: &str| json!({"type":"event_msg","payload":{"type":"thread_goal_updated","goal":{"objective":objective}}});
        let long = format!("Then profile it. {}", "x".repeat(700));
        write(
            &path,
            &[
                json!({"type":"session_meta","payload":{"id":ID,"cwd":"/work/api","source":"cli"}}),
                note("user_goal", "User set the goal: \"Fix the login test\""),
                updated("Fix the login test"),
                note("goal", "Continue working toward the active thread goal."),
                note("user_goal", "User set goal status: \"paused\"."),
                note(
                    "user_goal",
                    "User set the goal: [objective omitted; exceeds the evidence limit].",
                ),
                updated("Fix the login test"),
                updated(&long),
                updated(&long),
            ],
        );
        let scan = read(Provider::Codex, &path, None);
        let summary = scan.summary().unwrap();
        assert_eq!(summary.prompts, 2);
        assert_eq!(
            summary.first_prompt.as_deref(),
            Some("/goal Fix the login test")
        );
        assert!(
            summary
                .last_prompt
                .as_deref()
                .unwrap()
                .starts_with("/goal Then profile it.")
        );
    }

    #[test]
    fn a_long_codex_goal_is_found_when_its_text_comes_after_a_read() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rollout.jsonl");
        write(
            &path,
            &[
                json!({"type":"session_meta","payload":{"id":ID,"cwd":"/work/api","source":"cli"}}),
                json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<codex_internal_context source=\"user_goal\">\nUser set the goal: [objective omitted; exceeds the evidence limit].\n</codex_internal_context>"}]}}),
            ],
        );
        let before = read(Provider::Codex, &path, None);
        assert_eq!(before.summary().unwrap().prompts, 0);
        // As the catalog keeps it until the transcript grows.
        let kept: Scan = postcard::from_bytes(&postcard::to_stdvec(&before).unwrap()).unwrap();
        let objective = format!("Profile it. {}", "x".repeat(700));
        write(
            &path,
            &[
                json!({"type":"event_msg","payload":{"type":"thread_goal_updated","goal":{"objective":objective}}}),
            ],
        );
        let scan = read(Provider::Codex, &path, Some(&kept));
        let summary = scan.summary().unwrap();
        assert_eq!(summary.prompts, 1);
        assert!(
            summary
                .first_prompt
                .as_deref()
                .unwrap()
                .starts_with("/goal Profile it.")
        );
    }

    /// Current Codex rollouts carry the user's words only as completed items;
    /// the injected AGENTS.md and environment context are not prompts.
    #[test]
    fn a_codex_rollout_summarizes_its_user_messages_and_replies() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rollout.jsonl");
        let user = |text: &str| json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}});
        let item = |kind: &str, text: &str| json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":kind,"content":[{"type":"text","text":text}]}}});
        write(
            &path,
            &[
                json!({"type":"session_meta","payload":{"id":ID,"cwd":"/work/api","source":"cli","git":{"branch":"main"}}}),
                json!({"type":"turn_context","payload":{"model":"gpt-5.2-codex"}}),
                user("# AGENTS.md instructions\n\n<INSTRUCTIONS>\nx\n</INSTRUCTIONS>"),
                user("<environment_context>\n<cwd>/work/api</cwd>\n</environment_context>"),
                user("Profile the slow endpoint"),
                item("UserMessage", "Profile the slow endpoint"),
                item("AgentMessage", "Looking at the query plan."),
                json!({"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"Batching the query fixes it."}}),
            ],
        );
        let scan = read(Provider::Codex, &path, None);
        let summary = scan.summary().unwrap();
        assert_eq!(
            summary.first_prompt.as_deref(),
            Some("Profile the slow endpoint")
        );
        assert_eq!(summary.model.as_deref(), Some("gpt-5.2-codex"));
        assert_eq!(summary.branch.as_deref(), Some("main"));
        assert_eq!(
            summary.last_reply.as_deref(),
            Some("Batching the query fixes it.")
        );
        assert_eq!((summary.prompts, summary.replies), (1, 1));
        // A subagent's rollout is decided by its first record.
        let child = directory.path().join("child.jsonl");
        write(
            &child,
            &[
                json!({"type":"session_meta","payload":{"id":ID,"cwd":"/work/api","source":{"subagent":{}}}}),
            ],
        );
        let scan = read(Provider::Codex, &child, None);
        assert!(scan.summary().is_none());
        assert!(scan.settled_negative());
        // What it goes on to record is not read.
        std::fs::File::options()
            .append(true)
            .open(&child)
            .unwrap()
            .write_all(format!("{}\n", user("Profile it")).as_bytes())
            .unwrap();
        let grown = read(Provider::Codex, &child, Some(&scan));
        assert!(grown.settled_negative());
        assert_eq!(grown.offset, scan.offset);
        // Rewritten in place as a conversation, it is read from its start.
        std::fs::write(
            &child,
            format!(
                "{}\n{}\n",
                json!({"type":"session_meta","payload":{"id":ID,"cwd":"/work/api","source":"cli"}}),
                item("UserMessage", "Profile it")
            ),
        )
        .unwrap();
        let rewritten = read(Provider::Codex, &child, Some(&grown));
        assert_eq!(rewritten.summary().unwrap().prompts, 1);
    }

    #[test]
    fn names_rank_custom_then_generated_then_summary_and_ignore_other_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("t.jsonl");
        write(
            &path,
            &[
                claude_user(json!("Fallback prompt")),
                json!({"type":"summary","summary":"A summary"}),
                json!({"type":"ai-title","sessionId":ID,"aiTitle":"Generated"}),
                json!({"type":"custom-title","sessionId":"00000000-0000-4000-8000-000000000002","customTitle":"Other session"}),
                json!({"type":"custom-title","sessionId":ID,"cwd":"/elsewhere","customTitle":"Other directory"}),
                json!({"type":"custom-title","sessionId":ID,"isSidechain":true,"customTitle":"Sidechain"}),
            ],
        );
        assert_eq!(
            read(Provider::Claude, &path, None)
                .summary()
                .unwrap()
                .name
                .as_deref(),
            Some("Generated")
        );
        write(
            &path,
            &[
                json!({"type":"custom-title","sessionId":ID,"customTitle":"Mine"}),
                json!({"type":"ai-title","sessionId":ID,"aiTitle":"Later generated"}),
            ],
        );
        assert_eq!(
            read(Provider::Claude, &path, None)
                .summary()
                .unwrap()
                .name
                .as_deref(),
            Some("Mine")
        );
    }

    /// A forked conversation opens with its origin's records, under the
    /// origin's ID and directory; it resumes by its own, which its file and
    /// folder are named for.
    #[test]
    fn a_forked_claude_transcript_resumes_as_itself() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("-work-api");
        std::fs::create_dir(&folder).unwrap();
        let path = folder.join(format!("{ID}.jsonl"));
        let origin = "00000000-0000-4000-8000-000000000002";
        write(
            &path,
            &[
                json!({"type":"user","sessionId":origin,"cwd":"/scratch/one","message":{"content":"Origin question"}}),
                json!({"type":"custom-title","sessionId":origin,"customTitle":"Origin name"}),
                json!({"type":"user","sessionId":origin,"cwd":"/work/api","message":{"content":"Moved over"}}),
                json!({"type":"custom-title","sessionId":ID,"customTitle":"Forked name"}),
                json!({"type":"user","sessionId":ID,"cwd":"/work/api","message":{"content":"After the fork"}}),
            ],
        );
        let scan = read(Provider::Claude, &path, None);
        let summary = scan.summary().unwrap();
        assert_eq!(summary.id, ID);
        assert_eq!(summary.directory, Path::new("/work/api"));
        assert_eq!(summary.name.as_deref(), Some("Forked name"));
        assert_eq!(summary.prompts, 3);
        assert!(names_folder(Path::new("/work/api"), "-work-api"));
        let long = format!("/{}", "a".repeat(240));
        let named = format!("-{}", "a".repeat(199));
        assert!(names_folder(Path::new(&long), &format!("{named}-1x2y")));
        assert!(!names_folder(Path::new(&long), &named));
    }

    #[test]
    fn cancellation_keeps_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("t.jsonl");
        write(&path, &[claude_user(json!("Question"))]);
        assert!(scan(Provider::Claude, &path, None, &AtomicBool::new(true)).is_none());
    }

    /// Claude Code keeps the pictures of a message in its record.
    #[test]
    fn a_message_with_a_screenshot_is_read_like_any_other() {
        let screenshot = |text: &str, bytes: usize| {
            claude_user(json!([
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":"A".repeat(bytes)}},
                {"type":"text","text":text},
            ]))
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("t.jsonl");
        write(
            &path,
            &[
                screenshot("Why is this button cut off?", 300 * 1024),
                claude_reply("Its row is too narrow."),
                claude_user(json!("Widen it")),
                screenshot("Now the label wraps", 3 * READ_CHUNK),
            ],
        );
        let scan = read(Provider::Claude, &path, None);
        let summary = scan.summary().unwrap();
        assert_eq!((summary.prompts, summary.replies), (3, 1));
        assert_eq!(
            summary.first_prompt.as_deref(),
            Some("Why is this button cut off?")
        );
        assert_eq!(summary.last_prompt.as_deref(), Some("Now the label wraps"));
        assert_eq!(
            summary.asked,
            "Why is this button cut off?\nWiden it\nNow the label wraps"
        );
    }

    /// The message a chat opens with names it, however large its picture is.
    /// Nothing that starts past the limit is read.
    #[test]
    fn a_head_read_finishes_the_record_it_is_in() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(format!("{ID}.jsonl"));
        write(
            &path,
            &[
                claude_user(json!([
                    {"type":"image","source":{"type":"base64","media_type":"image/png","data":"A".repeat(HEAD_BYTES as usize)}},
                    {"type":"text","text":"Why is this button cut off?"},
                ])),
                claude_user(json!("Widen it")),
            ],
        );
        let mut offered = Vec::new();
        let accepted = first_prompt_with_images(
            Provider::Claude,
            &path,
            HEAD_BYTES,
            &AtomicBool::new(false),
            |prompt, has_image| {
                offered.push((prompt.to_owned(), has_image));
                None::<()>
            },
        );
        assert!(accepted.is_none());
        assert_eq!(offered, [("Why is this button cut off?".to_owned(), true)]);
    }

    #[test]
    fn oversized_records_are_skipped_without_losing_later_ones() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("t.jsonl");
        write(
            &path,
            &[
                claude_user(json!("Question")),
                claude_reply(&"x".repeat(MAX_RECORD_BYTES)),
                claude_reply("Short answer"),
            ],
        );
        let scan = read(Provider::Claude, &path, None);
        let summary = scan.summary().unwrap();
        assert_eq!(summary.replies, 1);
        assert_eq!(summary.last_reply.as_deref(), Some("Short answer"));
    }

    #[test]
    fn commands_keep_only_what_they_ask() {
        let command = |name: &str, args: &str| {
            format!(
                "<command-name>{name}</command-name>\n<command-message>{name}</command-message>\n<command-args>{args}</command-args>"
            )
        };
        assert_eq!(clean_prompt(Provider::Claude, &command("/clear", "")), None);
        assert_eq!(
            clean_prompt(Provider::Claude, &command("/solve-task", "fix resume")).as_deref(),
            Some("/solve-task fix resume")
        );
        assert_eq!(
            clean_prompt(
                Provider::Claude,
                "<local-command-stdout>Bye!</local-command-stdout>"
            ),
            None
        );
        assert_eq!(
            clean_prompt(
                Provider::Claude,
                "<task-notification>\n<task-id>b1</task-id>\n</task-notification>"
            ),
            None
        );
        assert_eq!(
            clean_prompt(Provider::Claude, "Review <this> diff").as_deref(),
            Some("Review <this> diff")
        );
        assert_eq!(
            clean_prompt(
                Provider::Muse,
                "<subagent_result subagent_id=\"sub-1\">done</subagent_result>"
            ),
            None
        );
    }

    #[test]
    fn a_muse_transcript_summarizes_prompts_replies_models_and_user_titles() {
        let directory = tempfile::tempdir().unwrap();
        let session_dir = directory.path().join(ID);
        std::fs::create_dir_all(&session_dir).unwrap();
        let path = session_dir.join("session.jsonl");
        let envelope = |seq: u64, payload_type: &str, payload: Value| {
            json!({
                "schema_version": 1,
                "id": format!("01a2c8e9-0000-7000-8000-{seq:012}"),
                "stream": {"kind": "session", "id": ID},
                "sequence": seq,
                "recorded_at": 1_798_667_068_000_000i64 + (seq as i64) * 1_000,
                "record_type": "event",
                "durability": "durable",
                "payload_type": payload_type,
                "payload_schema_version": 1,
                "payload": payload,
            })
        };
        let wrapped_meta = envelope(
            1,
            "runtime.session.metadata",
            json!({
                "kind": "metadata",
                "record": {
                    "workspace_root": "/work/muse-app",
                    "provider_id": "meta",
                    "model_id": "muse-spark-1.2",
                    "git_branch": "feat/muse"
                }
            }),
        );
        write(
            &path,
            &[
                json!({
                    "retained_frame": "session_bootstrap",
                    "children": [{"child_index": 0, "record_json": wrapped_meta.to_string()}]
                }),
                // Automatic Muse name is ignored as custom title.
                envelope(
                    2,
                    "session.name.changed",
                    json!({"source": "automatic", "new_name": "cool-canis"}),
                ),
                // Both started and user_prompt_display for one run count once.
                envelope(
                    3,
                    "runtime.session",
                    json!({
                        "kind": "run",
                        "run_id": "run-1",
                        "event": {"kind": "started", "prompt": "Fix the ACP parser"}
                    }),
                ),
                envelope(
                    4,
                    "runtime.session",
                    json!({
                        "kind": "run",
                        "run_id": "run-1",
                        "event": {"kind": "user_prompt_display", "prompt": "Fix the ACP parser"}
                    }),
                ),
                envelope(
                    5,
                    "runtime.session",
                    json!({
                        "kind": "run",
                        "run_id": "run-1",
                        "event": {"kind": "assistant_message_committed", "text": "Patched the parser."}
                    }),
                ),
                // A pushed subagent_result is not a user prompt.
                envelope(
                    6,
                    "runtime.session",
                    json!({
                        "kind": "run",
                        "run_id": "run-2",
                        "event": {"kind": "started", "prompt": "<subagent_result subagent_id=\"sub-1\">ok</subagent_result>"}
                    }),
                ),
            ],
        );

        let first = read(Provider::Muse, &path, None);
        let summary = first.summary().unwrap();
        assert_eq!(summary.id, ID);
        assert_eq!(summary.directory, Path::new("/work/muse-app"));
        assert_eq!(summary.branch.as_deref(), Some("feat/muse"));
        assert_eq!(summary.model.as_deref(), Some("muse-spark-1.2"));
        assert_eq!(summary.name, None);
        assert_eq!(summary.first_prompt.as_deref(), Some("Fix the ACP parser"));
        assert_eq!(summary.last_reply.as_deref(), Some("Patched the parser."));
        assert_eq!((summary.prompts, summary.replies), (1, 1));
        assert_eq!(summary.title().as_deref(), Some("Fix the ACP parser"));

        // User-chosen rename + incremental growth.
        write(
            &path,
            &[
                envelope(
                    7,
                    "session.name.changed",
                    json!({"source": "user", "new_name": "ACP parser fix"}),
                ),
                envelope(
                    8,
                    "runtime.session",
                    json!({
                        "kind": "run",
                        "run_id": "run-3",
                        "event": {"kind": "started", "prompt": "Add tests too"}
                    }),
                ),
            ],
        );
        let grown = read(Provider::Muse, &path, Some(&first));
        let summary = grown.summary().unwrap();
        assert_eq!(summary.name.as_deref(), Some("ACP parser fix"));
        assert_eq!(summary.title().as_deref(), Some("ACP parser fix"));
        assert_eq!(summary.prompts, 2);
        assert_eq!(summary.last_prompt.as_deref(), Some("Add tests too"));
    }
}
