//! What a conversation held before the compaction it was reopened from.
//!
//! OMP pages what the model still sees: the last compaction's summary, the
//! messages kept beside it and those since. Its session file keeps the rest,
//! one entry a line, each naming the entry before it and none written before
//! the one it names. So the file is read backwards, a slice at a time, from
//! that compaction up its chain of parents, which leaves out what other
//! branches hold without an index of the file.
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
    /// The compaction made at this time, which is all OMP says of it.
    Compaction(i64),
    Entry(String),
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

pub(super) struct Earlier {
    file: File,
    blobs: Option<PathBuf>,
    /// Everything before this is unread.
    end: u64,
    window: u64,
    /// `None` once the conversation's first entry is read.
    next: Option<Next>,
    /// The page being read, newest first.
    page: Vec<Value>,
    bytes: usize,
    /// The page holds a tool's result, and not yet the message that called
    /// it: one is shown by the other.
    awaits_call: bool,
    seen: MessageOccurrences,
    /// When to read on, while someone waits for a page.
    pub(super) wanted: Option<Instant>,
}

impl Earlier {
    /// Opens the file at `path`, when it is `session`'s, to read what comes
    /// before the compaction made at `compacted`.
    pub(super) fn open(path: &Path, session: &str, compacted: i64) -> Option<Self> {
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
            // `agent/sessions/PROJECT/SESSION.jsonl`, beside `agent/blobs`.
            blobs: path.ancestors().nth(3).map(|agent| agent.join("blobs")),
            end,
            window: SLICE,
            next: Some(Next::Compaction(compacted)),
            page: Vec::new(),
            bytes: 0,
            awaits_call: false,
            seen: MessageOccurrences::default(),
            wanted: None,
        })
    }

    /// Reads one slice. `Some` once a page is ready, with whether anything
    /// comes before it. What `held` has is in the conversation already.
    pub(super) fn read(&mut self, held: &MessageKeys) -> Result<Option<bool>, String> {
        if self.next.is_none() {
            return Ok(Some(false));
        }
        if self.end == 0 {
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
            self.entry(&bytes[from..line_end], held);
            self.end = start + from as u64;
            upto = from;
            if self.next.is_none() {
                return Ok(Some(false));
            }
            if self.full() {
                return Ok(Some(true));
            }
        }
        Ok(None)
    }

    /// The page that is ready, oldest first, each message with its key.
    pub(super) fn take_page(&mut self) -> Vec<(Value, String)> {
        self.bytes = 0;
        self.awaits_call = false;
        std::mem::take(&mut self.page)
            .into_iter()
            .rev()
            .map(|message| {
                let key = self.seen.next_key(&message);
                (message, key)
            })
            .collect()
    }

    /// The file can't be followed further. What was read of it is shown
    /// first, and the next request says why there is no more.
    fn broken(&self, reason: &str) -> Result<Option<bool>, String> {
        if self.page.is_empty() {
            Err(reason.into())
        } else {
            Ok(Some(true))
        }
    }

    fn full(&self) -> bool {
        !self.page.is_empty()
            && !self.awaits_call
            && (self.page.len() >= PAGE_MESSAGES || self.bytes >= PAGE_BYTES)
    }

    fn entry(&mut self, line: &[u8], held: &MessageKeys) {
        let Ok(head) = serde_json::from_slice::<Head>(line) else {
            return;
        };
        let compaction = match &self.next {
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
        self.next = head.parent_id.map(Next::Entry);
        if compaction {
            return;
        }
        let Some(mut message) = serde_json::from_slice(line).ok().and_then(message) else {
            return;
        };
        let role = text(&message, "role");
        if role == "toolResult" {
            self.awaits_call = true;
        } else if role == "assistant" {
            self.awaits_call = false;
        }
        if held.holds(&message) {
            // The results of its calls are in the conversation too.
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
        let Some(blobs) = &self.blobs else {
            return 0;
        };
        let mut size = 0;
        for block in message["content"].as_array_mut().into_iter().flatten() {
            if text(block, "type") == "image"
                && let Some(hash) = text(block, "data").strip_prefix(BLOB)
                && let Some(picture) = blob(blobs, hash)
            {
                let data = STANDARD.encode(picture);
                size += data.len();
                block["data"] = data.into();
            }
        }
        size
    }
}

/// Shows `item` as part of the past: a picture OMP no longer has says so, and
/// a call that never got its result is not still running.
pub(super) fn settle(item: &mut Item) {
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
        *description = "Picture no longer saved".into();
        *reference = None;
    }
    if item.content.status() == Some(ToolStatus::Running) {
        item.settle_tool(ToolStatus::Stopped, None, None, None);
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

/// The message OMP makes of an entry, or `None` for one that only records
/// something, such as a change of model.
fn message(mut entry: Value) -> Option<Value> {
    let role = match text(&entry, "type") {
        "message" => return Some(entry["message"].take()).filter(Value::is_object),
        "custom_message" => "custom",
        "compaction" => "compactionSummary",
        "branch_summary" => "branchSummary",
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
