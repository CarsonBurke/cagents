//! What Oh My Pi's session file holds of a conversation: what came before the
//! compaction it was reopened from, or all of it, for a reader that runs no
//! agent ([`super::saved_history`]).
//!
//! OMP pages what the model still sees: the last compaction's summary, the
//! messages kept beside it and those since. Its session file keeps the rest,
//! one entry a line, each naming the entry before it and none written before
//! the one it names. So the file is read backwards, a slice at a time, from
//! that compaction, or its last entry, up its chain of parents, which leaves out
//! what other branches hold without an index of the file.
use super::*;
use std::{
    fs::File,
    io::{self, Read},
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

/// How much of the file one read covers, for the conversation to go on
/// between reads.
pub(super) const SLICE: u64 = 8 * 1024 * 1024;
/// The longest entry read.
const MAX_ENTRY: u64 = 64 * 1024 * 1024;
const PAGE_MESSAGES: usize = 100;
const PAGE_BYTES: usize = 4 * 1024 * 1024;
/// Where the file's header is: its first line, or the one after its title.
const HEADER_BYTES: u64 = 64 * 1024;
/// How OMP names a picture it keeps in a file of its own.
const BLOB: &str = "blob:sha256:";

/// The entry a read is looking for.
enum Next {
    /// The one the conversation ended on, which is the last in the file.
    Newest,
    /// The compaction made at this time, which is all OMP says of it.
    Compaction(i64),
    Entry(String),
}

/// A message of a page.
pub(super) struct PageMessage {
    pub message: Value,
    pub key: String,
    /// It is the last reply to what the person asked.
    pub ended: bool,
}

/// What places an entry in the conversation.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Head {
    #[serde(rename = "type")]
    kind: String,
    id: Option<String>,
    parent_id: Option<String>,
    #[serde(default)]
    timestamp: Value,
}

/// The messages kept beside the compaction's summary. OMP pages them, but for
/// those it leaves out, such as a reply that was stopped, so they are passed
/// without a look at what each is.
struct Kept {
    /// The entry they start from, or the last one before them.
    edge: String,
    /// The edge is kept too.
    from_edge: bool,
    /// Where to read from after all when the edge is nowhere before the
    /// compaction: OMP then keeps nothing.
    end: u64,
    parent: String,
}

pub(super) struct Earlier {
    file: File,
    /// The folders a picture may be in, the likelier first.
    blobs: Vec<PathBuf>,
    /// Everything before this is unread.
    end: u64,
    window: u64,
    /// `None` once the conversation's first entry is read.
    next: Option<Next>,
    /// Until what was kept is passed.
    kept: Option<Kept>,
    /// What [`snapped`] says of the entry read before this one.
    newer: Option<[Value; 2]>,
    /// The page being read, newest first.
    page: Vec<Value>,
    bytes: usize,
    /// The page holds a tool's result, and not yet the message that called
    /// it: one is shown by the other.
    awaits_call: bool,
    seen: MessageOccurrences,
    /// A reply comes next after what was read, as far as is known, so a
    /// failure before it was got over.
    replied: bool,
    /// When to read on, while someone waits for a page.
    pub(super) wanted: Option<Instant>,
}

impl Earlier {
    /// Opens the file at `path`, when it is `session`'s, to read what comes
    /// before the compaction made at `compacted`. The launch keeps OMP's
    /// other data in `data`, when that is known.
    pub(super) fn open(
        path: &Path,
        session: &str,
        compacted: i64,
        data: Option<&Path>,
    ) -> Option<Self> {
        Self::open_at(path, session, Next::Compaction(compacted), data)
    }

    /// Opens the file at `path`, when it is `session`'s, to read all of it.
    pub(super) fn open_whole(path: &Path, session: &str, data: Option<&Path>) -> Option<Self> {
        let whole = Self::open_at(path, session, Next::Newest, data)?;
        Some(Self {
            replied: false,
            ..whole
        })
    }

    fn open_at(path: &Path, session: &str, next: Next, data: Option<&Path>) -> Option<Self> {
        if !path.is_absolute() {
            return None;
        }
        let (file, end) = regular(path)
            .inspect_err(|error| tracing::debug!(%error, "Cannot open Oh My Pi's session file"))
            .ok()?;
        let mut header = vec![0; end.min(HEADER_BYTES) as usize];
        file.read_exact_at(&mut header, 0).ok()?;
        header
            .split(|byte| *byte == b'\n')
            .take(2)
            .filter_map(|line| serde_json::from_slice::<Head>(line).ok())
            .find(|head| head.kind == "session")
            .filter(|head| head.id.as_deref() == Some(session))?;
        Some(Self {
            file,
            // Unless told otherwise OMP keeps `sessions/PROJECT/SESSION.jsonl`
            // beside `blobs`.
            blobs: data
                .into_iter()
                .chain(path.ancestors().nth(3))
                .map(|data| data.join("blobs"))
                .collect(),
            end,
            window: SLICE,
            next: Some(next),
            kept: None,
            newer: None,
            page: Vec::new(),
            bytes: 0,
            awaits_call: false,
            seen: MessageOccurrences::default(),
            replied: true,
            wanted: None,
        })
    }

    /// Reads one slice. `Some` once a page is ready, with whether anything
    /// comes before it. What `held` has is in the conversation already.
    pub(super) fn read(&mut self, held: &MessageKeys) -> Result<Option<bool>, String> {
        if self.next.is_none() && !self.keeps_nothing() {
            return Ok(Some(false));
        }
        if self.end == 0 {
            if matches!(self.next, Some(Next::Newest)) {
                return Ok(Some(false));
            }
            return self.broken("Oh My Pi's session file doesn't lead back to earlier messages.");
        }
        let start = self.end.saturating_sub(self.window);
        let mut bytes = vec![0; (self.end - start) as usize];
        self.file
            .read_exact_at(&mut bytes, start)
            .map_err(|error| format!("Couldn't read earlier messages: {error}"))?;
        // The slice can begin inside an entry, which the next one reads.
        let whole = if start == 0 {
            0
        } else {
            memchr::memchr(b'\n', &bytes).map_or(bytes.len(), |at| at + 1)
        };
        if whole == bytes.len() {
            if self.window >= MAX_ENTRY {
                return self.broken("An earlier message is too large to read.");
            }
            self.window = (self.window * 2).min(MAX_ENTRY);
            return Ok(None);
        }
        self.window = SLICE;
        let mut upto = bytes.len();
        while upto > whole {
            let line_end = upto - usize::from(bytes[upto - 1] == b'\n');
            let from =
                memchr::memrchr(b'\n', &bytes[whole..line_end]).map_or(whole, |at| whole + at + 1);
            self.end = start + from as u64;
            self.entry(&bytes[from..line_end], held);
            upto = from;
            if self.next.is_none() {
                return Ok(self.kept.is_none().then_some(false));
            }
            if self.full() {
                return Ok(Some(true));
            }
        }
        Ok(None)
    }

    /// The page that is ready, oldest first.
    pub(super) fn take_page(&mut self) -> Vec<PageMessage> {
        self.bytes = 0;
        self.awaits_call = false;
        let mut page: Vec<_> = std::mem::take(&mut self.page)
            .into_iter()
            .map(|message| {
                let mut ended = false;
                if is_exchange_message(&message) {
                    let reply = text(&message, "role") == "assistant";
                    ended = reply && !std::mem::replace(&mut self.replied, reply);
                }
                PageMessage {
                    message,
                    key: String::new(),
                    ended,
                }
            })
            .collect();
        page.reverse();
        for saved in &mut page {
            saved.key = self.seen.next_key(&saved.message);
        }
        page
    }

    /// The file can't be followed further. What was read of it is shown
    /// first, and the next request says why there is no more.
    fn broken(&mut self, reason: &str) -> Result<Option<bool>, String> {
        if self.keeps_nothing() {
            self.window = SLICE;
            Ok(None)
        } else if self.page.is_empty() {
            Err(reason.into())
        } else {
            Ok(Some(true))
        }
    }

    /// Goes back to read what was passed as kept, when the entry it starts
    /// from was not found.
    fn keeps_nothing(&mut self) -> bool {
        let Some(kept) = self.kept.take() else {
            return false;
        };
        self.end = kept.end;
        self.next = Some(Next::Entry(kept.parent));
        true
    }

    fn full(&self) -> bool {
        !self.page.is_empty()
            && !self.awaits_call
            && (self.page.len() >= PAGE_MESSAGES || self.bytes >= PAGE_BYTES)
    }

    /// Takes in the entry on `line`, which starts at `end`.
    fn entry(&mut self, line: &[u8], held: &MessageKeys) {
        let Ok(head) = serde_json::from_slice::<Head>(line) else {
            return;
        };
        let compaction = match &self.next {
            Some(Next::Newest) if head.id.is_some() && head.kind != "session" => false,
            // An entry without an ID is from before OMP linked them.
            Some(Next::Compaction(at))
                if head.kind == "compaction"
                    && head.id.is_some()
                    && milliseconds(&head.timestamp) == Some(*at) =>
            {
                true
            }
            Some(Next::Entry(id)) if head.id.as_ref() == Some(id) => false,
            _ => return,
        };
        let parent = head.parent_id;
        self.next = parent.clone().map(Next::Entry);
        if let Some(kept) = &self.kept {
            if head.id.as_ref() != Some(&kept.edge) {
                return;
            }
            let from_edge = kept.from_edge;
            self.kept = None;
            self.newer = None;
            if from_edge {
                return;
            }
        }
        let Ok(entry) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        let newer = std::mem::replace(&mut self.newer, snapped(&entry));
        if compaction {
            self.kept = parent.and_then(|parent| kept(&entry, self.end, parent));
            return;
        }
        if newer.is_some() && newer == self.newer {
            return;
        }
        let Some(mut message) = message(entry) else {
            return;
        };
        let role = text(&message, "role");
        if role == "toolResult" {
            self.awaits_call = true;
        } else if role == "assistant" {
            self.awaits_call = false;
        }
        // OMP asked again for a reply that broke off, and got it whole. It goes
        // on from one that had made calls, whose work isn't done again.
        let retried = role == "assistant"
            && !matches!(message["retryRecovery"], Value::Null | Value::Bool(false))
            && !message["content"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|block| text(block, "type") == "toolCall");
        if retried || held.holds(&message) {
            // The results of its calls go with it.
            let calls: HashSet<&str> = message["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|block| text(block, "type") == "toolCall")
                .map(|block| text(block, "id"))
                .collect();
            self.page.retain(|result| {
                text(result, "role") != "toolResult" || !calls.contains(text(result, "toolCallId"))
            });
            return;
        }
        self.bytes += line.len() + self.pictures(&mut message);
        self.page.push(message);
    }

    /// Puts back the pictures OMP keeps beside its sessions, and says how
    /// large they are. One that is gone keeps its name, for [`settle`].
    fn pictures(&self, message: &mut Value) -> usize {
        let mut size = 0;
        for block in message["content"].as_array_mut().into_iter().flatten() {
            if text(block, "type") == "image"
                && let Some(hash) = text(block, "data").strip_prefix(BLOB)
                && let Some(picture) = self.blobs.iter().find_map(|blobs| blob(blobs, hash))
            {
                let data = STANDARD.encode(picture);
                size += data.len();
                block["data"] = data.into();
            }
        }
        size
    }
}

/// Shows `item` as part of the past: a picture that wasn't found says so, and
/// a call that never got its result is `unanswered`, not still running.
pub(super) fn settle(item: &mut Item, unanswered: ToolStatus) {
    if let ItemContent::Image {
        path,
        description,
        reference,
        ..
    } = &mut item.content
        && path
            .split_once(";base64,")
            .is_some_and(|(_, data)| data.starts_with(BLOB))
    {
        path.clear();
        *description = "Picture not found".into();
        *reference = None;
    }
    if item.content.status() == Some(ToolStatus::Running) {
        item.settle_tool(unanswered, None, None, None);
    }
}

/// The file at `path` and its length, when it is a file and not a link.
fn regular(path: &Path) -> io::Result<(File, u64)> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok((file, metadata.len()))
}

/// The picture saved as `hash`, which names a file and so is held to what a
/// hash looks like.
fn blob(blobs: &Path, hash: &str) -> Option<Vec<u8>> {
    if hash.len() != 64
        || !hash
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    let (file, length) = regular(&blobs.join(hash)).ok()?;
    if length == 0 || length > MAX_IMAGE {
        return None;
    }
    let mut picture = Vec::with_capacity(length as usize);
    file.take(MAX_IMAGE).read_to_end(&mut picture).ok()?;
    Some(picture)
}

/// What `compaction`, which starts at `end` and follows `parent`, kept beside
/// its summary. One that keeps a provider's own history instead has OMP page
/// only the messages since that was taken.
fn kept(compaction: &Value, end: u64, parent: String) -> Option<Kept> {
    let first = text(compaction, "firstKeptEntryId");
    let replaced =
        compaction["preserveData"]["openaiRemoteCompaction"]["replacementHistory"].is_array();
    let from_edge = !replaced && !first.is_empty();
    let edge = if from_edge {
        first
    } else {
        text(compaction, "providerReplayThroughEntryId")
    };
    (!edge.is_empty()).then(|| Kept {
        edge: edge.into(),
        from_edge,
        end,
        parent,
    })
}

/// What a `snapcompact` compaction has in common with the one OMP can write
/// right after it, in its place.
fn snapped(entry: &Value) -> Option<[Value; 2]> {
    (text(entry, "type") == "compaction" && text(entry, "method") == "snapcompact")
        .then(|| ["firstKeptEntryId", "tokensBefore"].map(|field| entry[field].clone()))
}

/// The message OMP makes of an entry, or `None` for one that only records
/// something, such as a change of model.
fn message(mut entry: Value) -> Option<Value> {
    let role = match text(&entry, "type") {
        "message" => return Some(entry["message"].take()).filter(Value::is_object),
        "custom_message" => "custom",
        "compaction" => "compactionSummary",
        // An empty one marks where an empty reply was discarded.
        "branch_summary" if !text(&entry, "summary").is_empty() => "branchSummary",
        "reset_boundary" => "resetBoundary",
        _ => return None,
    };
    let at = milliseconds(&entry["timestamp"]);
    entry["role"] = role.into();
    entry["timestamp"] = at.into();
    Some(entry)
}

/// An entry's time is written out, where a message's counts milliseconds.
fn milliseconds(timestamp: &Value) -> Option<i64> {
    match timestamp.as_str() {
        Some(written) => written
            .parse::<jiff::Timestamp>()
            .ok()
            .map(|at| at.as_millisecond()),
        None => timestamp.as_i64(),
    }
}
