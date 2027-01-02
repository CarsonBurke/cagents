//! A Codex conversation read from its saved rollout, without an app-server.
//!
//! The rollout's `response_item` messages are the conversation as the model
//! saw it, including history a forked or resumed thread replays before its
//! first turn. Codex's own harness context travels among the user messages and
//! is left out; a newer Codex also records what was said as turn items, which
//! hold none of it, and those are read instead. Tool calls come from the
//! richer `item_completed` turn items, which carry exit codes and each edit's
//! patch; a rollout written before Codex recorded those items gives an edit's
//! patch in its `patch_apply_end` event instead. A raw call is kept unless an
//! item in the same turn records that invocation's work, so calls no item
//! describes stay visible beside the richer items. Turns written before Codex
//! recorded turn items keep all their raw calls. One rollout can hold both: a
//! newer Codex appends to a conversation an older one began, and a forked
//! thread replays its parent's turns with their raw calls alone.
//!
//! A newer Codex copies nothing into a fork, nor into the rollout it begins
//! when the person goes back to an earlier message. Such a rollout names the
//! one that has what came before, and how much of it; here they read as one,
//! with the byte offsets and lines of all of them in a row.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs::{File, Metadata},
    io::{BufRead, BufReader, Read},
    ops::Range,
    os::unix::fs::FileExt as _,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};

use serde::Deserialize;
use serde_json::Value;

use super::super::{saved, terminal_output};
use super::{errors::error_report, recorded_agents, stopped_commands, terminals};
use crate::agent::codex::{GoalRecord, LONG_GOAL, goal_record, long_goal};
use crate::agent::{CodexHistoryBase, CodexRolloutHead, Provider};
use crate::agent_execution::transcript::{CURSOR_DIGITS, cursor_digits, is_short_cursor};
use crate::chat::failure::mark_provider_error;
use crate::chat::turn_work::TurnWork;
use crate::chat::{
    ChangeKind, CommandAction, DeliveryKind, FileChange, Item, ItemContent, Phase, Role,
    ToolStatus, Usage,
};

mod live_ids;

use live_ids::LiveIds;

/// About how much of a rollout is read at a time for a page of a saved
/// conversation. Turns stay whole, so one read can cover more.
const PAGE_BYTES: u64 = 1024 * 1024;
/// How many items a page holds before it stops taking in earlier turns.
const PAGE_ITEMS: usize = 100;
/// How much text and output a page holds before it does the same: a few long
/// replies can be as large as a whole conversation of short ones.
const PAGE_TEXT: usize = 2 * 1024 * 1024;
/// Keep an opening lookup cheap even when a conversation begins with images,
/// tool output or lengthy instructions.
const OPENING_BYTES: u64 = 16 * 1024 * 1024;
const OPENING_RECORD_BYTES: u64 = 256 * 1024;
/// How many rollouts one can continue, each through the last.
const EARLIER_ROLLOUTS: usize = 256;
/// Tool output kept per call. A transcript clips it far shorter unless asked
/// for whole output, and this bounds what a long session holds in memory.
const TOOL_OUTPUT: usize = 64 * 1024;
/// The patches kept for one edit's files, as much as a live item may hold.
const EDIT_PATCHES: usize = 512 * 1024;
/// Openings of the user-role messages Codex itself injects: project
/// instructions, environment, skill bodies, hooks and app-page context. What
/// it writes about a goal is told by [`goal_record`].
const HARNESS_CONTEXT: &[&str] = &[
    "# AGENTS.md instructions",
    "<environment_context>",
    "<user_instructions>",
    "<skill>",
    "<turn_aborted>",
    "<subagent_notification>",
    "<external_codex_apps_open_page>",
    "<hook_prompt",
    "<recommended_plugins>",
];

/// Every item in the rollout at `path`, oldest first.
pub fn read(path: &Path) -> Result<Vec<Item>, String> {
    Ok(Rollout::open(path)?.read().0)
}

/// A finished conversation, read from its end a page at a time: it can be far
/// too long to hold at once.
pub struct Pages {
    rollout: Rollout,
    batches: Vec<Batch>,
    /// How many of the batches, oldest first, were not handed over yet.
    remaining: usize,
    /// The steps read so far that finished after their turn, by ID.
    late: HashSet<String>,
}

impl Pages {
    pub fn open(path: &Path) -> Result<Self, String> {
        let rollout = Rollout::open(path)?;
        let batches = rollout
            .batches(PAGE_BYTES, false)
            .map_err(|error| error.to_string())?;
        Ok(Self {
            remaining: batches.len(),
            rollout,
            batches,
            late: HashSet::new(),
        })
    }

    pub fn are_several(&self) -> bool {
        self.batches.len() > 1
    }

    pub fn has_earlier(&self) -> bool {
        self.remaining > 0
    }

    /// The items before those already handed over, oldest first, under the IDs
    /// the live chat gives them, so that a reader's place holds when it takes
    /// over. A failed read can be tried again.
    pub fn earlier(&mut self) -> std::io::Result<Vec<Item>> {
        let mut remaining = self.remaining;
        let mut read = Vec::new();
        let (mut count, mut text) = (0, 0);
        while remaining > 0 && count < PAGE_ITEMS && text < PAGE_TEXT {
            let items = self
                .rollout
                .replay_as_live(&self.batches[remaining - 1], &mut self.late)?;
            remaining -= 1;
            count += items.len();
            text += items
                .iter()
                .map(|item| item.content.byte_len())
                .sum::<usize>();
            read.push(items);
        }
        self.remaining = remaining;
        Ok(read.into_iter().rev().flatten().collect())
    }
}

/// What was stopped from here in ways a rollout doesn't tell.
#[derive(Default)]
struct Stops {
    /// The turns an update stopped, rather than the person.
    updated_turns: HashSet<String>,
    /// The commands the person stopped, which read as failed.
    commands: HashSet<String>,
    /// Who stopped the thread's turns, by the marker a live stop leaves.
    causes: crate::chat::protocol::stop_causes::Causes,
}

impl Stops {
    /// Those of the rollout at `path` (or its known `thread`), as kept under
    /// `root`.
    fn of(path: &Path, thread: Option<&str>, root: Option<&Path>) -> Self {
        let named;
        let thread = match thread {
            Some(thread) => Some(thread),
            None => {
                named = Provider::Codex.session_file_id(path);
                named.as_deref()
            }
        };
        Self {
            updated_turns: crate::chat::protocol::turns_stopped_by_updates(),
            commands: stopped_commands::load(root, thread),
            causes: crate::chat::protocol::stop_causes::load_codex(root, thread),
        }
    }
}

/// One securely opened rollout, after those it continues, and the file
/// version we observed on opening it.
pub struct Rollout {
    /// What it continues, oldest first. Codex only appends to a rollout, so
    /// these stay as they are.
    earlier: Vec<Earlier>,
    /// Whether some of what it continues could not be found.
    incomplete: bool,
    /// The thread it says it is of.
    thread: Option<String>,
    /// See [`CodexRolloutHead::paginated`]. What it continues is alike.
    paginated: bool,
    file: File,
    metadata: Metadata,
    stops: Stops,
}

/// The beginning of a rollout, which another continues.
struct Earlier {
    path: PathBuf,
    /// The thread it says it is of, which a fork continues from outside.
    thread: Option<String>,
    file: File,
    bytes: u64,
}

impl Earlier {
    /// All that `head`, read from the rollout at `path`, continues, oldest
    /// first, and whether some of it is missing.
    fn all(path: &Path, head: CodexRolloutHead) -> (Vec<Self>, bool) {
        let mut earlier = Vec::new();
        let mut visited = HashSet::new();
        let mut base = head.base();
        while let Some(CodexHistoryBase {
            rollout,
            end_byte_offset: bytes,
            ..
        }) = base
        {
            let opened = if visited.contains(&rollout) || visited.len() == EARLIER_ROLLOUTS {
                Err("The Codex rollouts continue each other without end".into())
            } else {
                Self::open(path, &rollout, bytes)
            };
            match opened {
                Ok((part, head)) => {
                    earlier.push(part);
                    base = head.base();
                }
                Err(error) => {
                    tracing::debug!(%error, "What a Codex rollout continues could not be read");
                    earlier.reverse();
                    return (earlier, true);
                }
            }
            visited.insert(rollout);
        }
        earlier.reverse();
        (earlier, false)
    }

    fn open(path: &Path, id: &str, bytes: u64) -> Result<(Self, CodexRolloutHead), String> {
        let path = crate::agent::codex_base_rollout(path, id)?;
        let (file, metadata) = open(&path)?;
        let mut last = [0];
        if metadata.len() < bytes
            || file.read_exact_at(&mut last, bytes - 1).is_err()
            || last != *b"\n"
        {
            return Err("The earlier Codex rollout does not hold what was continued".into());
        }
        let mut head = CodexRolloutHead::read(&file);
        let part = Self {
            path,
            thread: head.id.take(),
            file,
            bytes,
        };
        Ok((part, head))
    }
}

/// The other files that hold what the thread whose rollout is at `path` did,
/// newest first and each with how many of its bytes do, and whether one is
/// missing. What a fork continues is not the fork's own doing.
pub fn earlier_of_thread(path: &Path) -> (Vec<(PathBuf, u64)>, bool) {
    let Ok((file, _)) = open(path) else {
        return (Vec::new(), false);
    };
    let mut head = CodexRolloutHead::read(&file);
    let thread = head.id.take();
    let (earlier, incomplete) = Earlier::all(path, head);
    let all = earlier.len();
    let own: Vec<_> = earlier
        .into_iter()
        .rev()
        .take_while(|part| part.thread == thread)
        .map(|part| (part.path, part.bytes))
        .collect();
    let missing = incomplete && own.len() == all;
    (own, missing)
}

impl Rollout {
    pub fn open(path: &Path) -> Result<Self, String> {
        let mut rollout = Self::open_records(path)?;
        rollout.stops = Stops::of(path, rollout.thread.as_deref(), saved::root().as_deref());
        Ok(rollout)
    }

    /// Opens it for its records, without what cagents knows of its turns.
    fn open_records(path: &Path) -> Result<Self, String> {
        let (file, metadata) = open(path)?;
        let mut head = CodexRolloutHead::read(&file);
        let thread = head.id.take();
        let paginated = head.paginated();
        let (earlier, incomplete) = Earlier::all(path, head);
        Ok(Self {
            earlier,
            incomplete,
            thread,
            paginated,
            file,
            metadata,
            stops: Stops::default(),
        })
    }

    /// How long it is with all it continues.
    pub fn bytes(&self) -> u64 {
        let earlier: u64 = self.earlier.iter().map(|part| part.bytes).sum();
        earlier + self.metadata.len()
    }

    /// The first item of a conversation that lacks its start.
    fn missing_start(&self) -> Option<Item> {
        self.incomplete.then(|| Item {
            id: line_id(0),
            role: Role::System,
            content: notice(
                "Earlier messages are not shown",
                "Codex kept them in another file, which could not be read.",
            ),
            started_at: None,
            at: None,
        })
    }

    pub fn metadata(&self) -> &Metadata {
        &self.metadata
    }

    pub fn supports_revision_cache(&self) -> bool {
        cagents::fs_watch::filesystem::supports_open_file_revisions(&self.file)
    }

    pub fn current_metadata(&self) -> std::io::Result<Metadata> {
        self.file.metadata()
    }

    /// Reads up to the opening length. Return closing metadata only when the
    /// whole span was read, so a partial read cannot seed a reusable snapshot.
    pub fn read(self) -> (Vec<Item>, Option<Metadata>) {
        let mut reader = self.span(0, self.bytes());
        let mut items = self.parse(&mut reader, 0);
        items.splice(0..0, self.missing_start());
        let finished = (reader.limit() == 0)
            .then(|| self.file.metadata().ok())
            .flatten();
        (items, finished)
    }

    /// What the conversation says since Codex last took turns back, or `None`
    /// if it never did. The [items](Self::read) don't tell: they still have
    /// those turns.
    pub fn since_turns_were_taken_back(&self) -> std::io::Result<Option<Vec<Item>>> {
        // In a message these quotes would be escaped.
        const RECORD: &[u8] = b"\"type\":\"thread_rolled_back\"";
        let finder = memchr::memmem::Finder::new(RECORD);
        let mut reader = self.span(0, self.bytes());
        let mut buffer = vec![0; 256 * 1024];
        let mut start = 0;
        let mut kept = 0;
        let mut last = None;
        loop {
            let read = match reader.read(&mut buffer[kept..]) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            let end = kept + read;
            if let Some(at) = finder.find_iter(&buffer[..end]).last() {
                last = Some(start + at as u64);
            }
            // The record can begin at the end of what was read.
            let rest = end.saturating_sub(RECORD.len() - 1);
            buffer.copy_within(rest..end, 0);
            start += rest as u64;
            kept = end - rest;
        }
        // What is left of the record's own line is none by itself.
        Ok(last.map(|at| self.parse(&mut self.span(at, self.bytes() - at), 0)))
    }

    /// What the turn did after the message its sender gave the ID `message`
    /// (`clientUserMessageId`), or `None` if it isn't there.
    pub fn after_message(&self, message: &str) -> std::io::Result<Option<After>> {
        let mut reader = BufReader::with_capacity(64 * 1024, self.span(0, self.bytes()));
        let mut record = Vec::new();
        let mut end = 0;
        for line in 1.. {
            record.clear();
            let bytes = reader.read_until(b'\n', &mut record)?;
            if bytes == 0 {
                break;
            }
            end += bytes as u64;
            if std::str::from_utf8(&record).is_ok_and(|record| record.contains(message))
                && serde_json::from_slice::<Value>(&record).is_ok_and(|record| {
                    let item = &record["payload"]["item"];
                    record["payload"]["type"] == "item_completed"
                        && item["type"] == "UserMessage"
                        && item["client_id"] == message
                })
            {
                let turn = rest_of_turn(&mut reader)?;
                return Ok(Some(After {
                    items: self.parse(self.span(end, turn.bytes), line),
                    usage: turn.usage,
                    answered: turn.answered,
                    stopped: turn.stopped,
                }));
            }
        }
        Ok(None)
    }

    /// What the turn did that a service asked for at `asked_ms`, while Codex
    /// had nothing else to do, before that service ended at `service_ended_ms`,
    /// both Unix times in milliseconds. That is the last one begun before the
    /// service ended, as Codex can begin others by itself since, or, where that
    /// one was over before this was asked for, the next. `None` if there is none
    /// yet, or if a turn doesn't say when it began or ended.
    pub fn turn_asked_at(
        &self,
        asked_ms: u64,
        service_ended_ms: u64,
    ) -> std::io::Result<Option<After>> {
        let mut reader = BufReader::with_capacity(64 * 1024, self.span(0, self.bytes()));
        let mut record = Vec::new();
        let mut end = 0;
        let mut turn = None;
        for line in 1.. {
            record.clear();
            let bytes = reader.read_until(b'\n', &mut record)?;
            if bytes == 0 {
                break;
            }
            end += bytes as u64;
            let Some((begins, at_ms)) = turn_boundary(&record) else {
                continue;
            };
            let Some(at_ms) = at_ms else {
                return Ok(None);
            };
            if begins {
                if turn.is_some() && at_ms >= service_ended_ms {
                    break;
                }
                turn = Some((end, line));
            } else if at_ms <= asked_ms {
                turn = None;
            }
        }
        let Some((start, line)) = turn else {
            return Ok(None);
        };
        let rest = self.span(start, self.bytes() - start);
        let turn = rest_of_turn(&mut BufReader::with_capacity(64 * 1024, rest))?;
        Ok(Some(After {
            items: self.parse(self.span(start, turn.bytes), line),
            usage: turn.usage,
            answered: turn.answered,
            stopped: turn.stopped,
        }))
    }

    /// Index whole turns and physical line numbers. Cold cursor reads also
    /// capture potential explicit IDs without decoding ordinary records.
    pub fn batches(&self, target_bytes: u64, capture_ids: bool) -> std::io::Result<Vec<Batch>> {
        self.batches_from(Position::default(), target_bytes, capture_ids)
    }

    /// The batches of a rollout that has only grown since `known` were
    /// indexed with the same target. The last of them can have grown too, so
    /// reading starts over from there.
    pub fn grown_batches(
        &self,
        known: &[Batch],
        target_bytes: u64,
        capture_ids: bool,
    ) -> std::io::Result<Vec<Batch>> {
        let Some((last, whole)) = known.split_last() else {
            return self.batches(target_bytes, capture_ids);
        };
        let mut batches = whole.to_vec();
        batches.extend(self.batches_from(last.start, target_bytes, capture_ids)?);
        Ok(batches)
    }

    /// Index from `first`, which has to begin the file or a turn.
    fn batches_from(
        &self,
        first: Position,
        target_bytes: u64,
        capture_ids: bool,
    ) -> std::io::Result<Vec<Batch>> {
        const TURN_MARKER_BYTES: u64 = 4096;
        let record_bytes = if capture_ids {
            ID_RECORD_BYTES
        } else {
            TURN_MARKER_BYTES
        };
        let end = self.bytes();
        let length = end.saturating_sub(first.byte);
        let mut reader = BufReader::with_capacity(64 * 1024, self.span(first.byte, length));
        let mut batches = Vec::new();
        let mut start = Boundary {
            position: first,
            ..Boundary::default()
        };
        let mut turn = start;
        let mut next = start;
        let mut explicit = capture_ids.then(Vec::new);
        let mut head = Vec::new();
        while next.position.byte < end {
            head.clear();
            let (bytes, complete) = read_record(&mut reader, record_bytes, &mut head)?;
            if complete && bytes <= TURN_MARKER_BYTES && starts_turn(&head) {
                if next.position.byte - start.position.byte > target_bytes && start != turn {
                    batches.push(Batch::new(start, turn, explicit.as_deref()));
                    start = turn;
                }
                if next.position.byte - start.position.byte >= target_bytes {
                    batches.push(Batch::new(start, next, explicit.as_deref()));
                    start = next;
                }
                turn = next;
            }
            if let Some(explicit) = explicit.as_mut() {
                next.capture_ids(complete.then_some(head.as_slice()), explicit);
            }
            next.position.byte += bytes;
            next.position.line += 1;
        }
        if next != start {
            // The last turn can itself push the last group over budget.
            if next.position.byte - start.position.byte > target_bytes && start != turn {
                batches.push(Batch::new(start, turn, explicit.as_deref()));
                start = turn;
            }
            batches.push(Batch::new(start, next, explicit.as_deref()));
        }
        Ok(batches)
    }

    /// Index only batches the cursor search actually visits. An oversized or
    /// unfamiliar record makes the batch a candidate for normal replay.
    pub fn id_hints(&self, batch: &Batch, max_hints: usize) -> std::io::Result<IdHints> {
        if self.incomplete && batch.start.byte == 0 {
            // It has an item no record gives.
            return Ok(IdHints::default());
        }
        let lines = batch.start.line..batch.end.line;
        match &batch.explicit {
            ExplicitIds::Known(ids) => {
                return Ok(IdHints::captured(
                    ids.clone(),
                    lines,
                    batch.bytes(),
                    max_hints,
                ));
            }
            ExplicitIds::Unknown => return Ok(IdHints::default()),
            ExplicitIds::Unscanned => {}
        }
        let mut reader =
            BufReader::with_capacity(64 * 1024, self.span(batch.start.byte, batch.bytes()));
        let mut hints = Vec::new();
        let mut head = Vec::new();
        for line in lines {
            head.clear();
            let (_, complete) = read_record(&mut reader, ID_RECORD_BYTES, &mut head)?;
            let Some(record) = complete
                .then(|| serde_json::from_slice::<IdentityRecord<'_>>(&head).ok())
                .flatten()
            else {
                return Ok(IdHints::default());
            };
            if let Some(hint) = record.hint(line) {
                if hints.len() == max_hints {
                    return Ok(IdHints::default());
                }
                hints.push(hint);
            }
        }
        if !reader.fill_buf()?.is_empty() || reader.into_inner().limit() != 0 {
            return Err(short_read());
        }
        Ok(IdHints::known(hints))
    }

    /// The descriptor and the batch table must have the same revision.
    pub fn replay(&self, batch: &Batch) -> std::io::Result<Vec<Item>> {
        self.replay_with(batch, |reader| self.parse(reader, batch.start.line))
    }

    /// [`Self::replay`], under the IDs the live chat gives the items. `late`
    /// goes from each batch to the one before it.
    fn replay_as_live(
        &self,
        batch: &Batch,
        late: &mut HashSet<String>,
    ) -> std::io::Result<Vec<Item>> {
        self.replay_with(batch, |reader| {
            let mut ids = LiveIds::default();
            let rows = parse_rows(
                reader,
                batch.start.line,
                self.paginated,
                &self.stops,
                Some(&mut ids),
            );
            ids.apply(rows, late)
        })
    }

    fn replay_with(
        &self,
        batch: &Batch,
        parse: impl FnOnce(&mut std::io::Take<Positioned<'_>>) -> Vec<Item>,
    ) -> std::io::Result<Vec<Item>> {
        let mut reader = self.span(batch.start.byte, batch.bytes());
        let mut items = parse(&mut reader);
        if reader.limit() != 0 {
            return Err(short_read());
        }
        if batch.start.byte == 0 {
            items.splice(0..0, self.missing_start());
        }
        tracing::trace!(
            bytes = batch.bytes(),
            records = batch.end.line - batch.start.line,
            "replayed Codex transcript batch"
        );
        Ok(items)
    }

    /// What the rollout ended on when it was opened.
    pub fn ending(&self) -> std::io::Result<Ending> {
        const BYTES: u64 = 4096;
        let end = self.bytes();
        let mut bytes = vec![0; end.min(BYTES) as usize];
        let start = end - bytes.len() as u64;
        self.span(start, end - start).read_exact(&mut bytes)?;
        Ok(Ending { end, bytes })
    }

    /// Whether the rollout still holds `ending` where it was. Codex only
    /// appends to a rollout, so one that does still has all that came before.
    pub fn continues(&self, ending: &Ending) -> bool {
        let mut bytes = vec![0; ending.bytes.len()];
        let start = ending.end - ending.bytes.len() as u64;
        self.span(start, ending.end - start)
            .read_exact(&mut bytes)
            .is_ok()
            && bytes == ending.bytes
    }

    fn parse(&self, records: impl Read, first_line: usize) -> Vec<Item> {
        parse_from(records, first_line, self.paginated, &self.stops)
    }

    fn span(&self, offset: u64, bytes: u64) -> std::io::Take<Positioned<'_>> {
        Positioned {
            rollout: self,
            offset,
        }
        .take(bytes)
    }

    /// Reads at `offset` from the start of all it continues.
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
        let mut start = 0;
        for part in &self.earlier {
            let end = start + part.bytes;
            if offset < end {
                let bytes = (buffer.len() as u64).min(end - offset) as usize;
                return part.file.read_at(&mut buffer[..bytes], offset - start);
            }
            start = end;
        }
        self.file.read_at(buffer, offset - start)
    }
}

struct Positioned<'a> {
    rollout: &'a Rollout,
    offset: u64,
}

impl Read for Positioned<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let bytes = self.rollout.read_at(buffer, self.offset)?;
        self.offset += bytes as u64;
        Ok(bytes)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Position {
    byte: u64,
    line: usize,
}

/// The last bytes of a rollout and where they ended.
pub struct Ending {
    end: u64,
    bytes: Vec<u8>,
}

impl Ending {
    /// How long the rollout was.
    pub fn end(&self) -> u64 {
        self.end
    }
}

/// A range beginning at the file's start or a confirmed turn boundary.
#[derive(Clone)]
pub struct Batch {
    start: Position,
    end: Position,
    explicit: ExplicitIds,
}

#[derive(Clone)]
enum ExplicitIds {
    Unscanned,
    Known(Arc<[IdHint]>),
    Unknown,
}

impl Batch {
    fn new(start: Boundary, end: Boundary, explicit: Option<&[IdHint]>) -> Self {
        let explicit = match explicit {
            None => ExplicitIds::Unscanned,
            Some(ids) if start.unindexed == end.unindexed => {
                let mut ids = ids[start.ids..end.ids].to_vec();
                ids.sort_unstable();
                ids.dedup();
                ExplicitIds::Known(ids.into())
            }
            Some(_) => ExplicitIds::Unknown,
        };
        Self {
            start: start.position,
            end: end.position,
            explicit,
        }
    }

    pub fn bytes(&self) -> u64 {
        self.end.byte - self.start.byte
    }
}

/// A conservative membership test. Unknown batches must be replayed.
#[derive(Default)]
pub struct IdHints {
    possible: Option<Arc<[IdHint]>>,
    generated: Option<GeneratedIds>,
}

struct GeneratedIds {
    lines: Range<usize>,
    digests: GeneratedDigests,
}

enum GeneratedDigests {
    Exact(Box<[IdHint]>),
    Filter {
        batch_bytes: u64,
        filter: OnceLock<LineFilter>,
    },
}

impl GeneratedIds {
    fn may_have_digest(&self, hint: IdHint) -> bool {
        match &self.digests {
            GeneratedDigests::Exact(digests) => digests.binary_search(&hint).is_ok(),
            GeneratedDigests::Filter {
                batch_bytes,
                filter,
            } => filter
                .get_or_init(|| LineFilter::from_lines(self.lines.clone(), *batch_bytes))
                .may_contain(hint),
        }
    }
}

/// A Bloom filter bounds the space per batch and the work per lookup after
/// the exact digest budget fills. A positive result still requires replay.
struct LineFilter(Box<[u64]>);

impl LineFilter {
    fn from_lines(lines: Range<usize>, batch_bytes: u64) -> Self {
        // A batch keeps whole turns and can be much larger than the usual
        // 256 KiB target. Size for those turns while bounding aggregate memory
        // by the rollout's byte limit (one word per 256 bytes, rounded up).
        let max_words = (batch_bytes as usize).div_ceil(256).next_power_of_two();
        let words = lines.len().div_ceil(4).next_power_of_two().min(max_words);
        let mut bits = vec![0; words].into_boxed_slice();
        for line in lines {
            for (word, mask) in Self::positions(line_hint(line), words) {
                bits[word] |= mask;
            }
        }
        Self(bits)
    }

    fn may_contain(&self, hint: IdHint) -> bool {
        Self::positions(hint, self.0.len()).all(|(word, mask)| self.0[word] & mask != 0)
    }

    fn positions(hint: IdHint, words: usize) -> impl Iterator<Item = (usize, u64)> {
        let hash = hint.0.into_iter().fold(0u64, |hash, digit| {
            let digit = if digit <= b'9' {
                digit - b'0'
            } else {
                digit - b'a' + 10
            };
            hash * 16 + u64::from(digit)
        });
        let table_mask = words * 64 - 1;
        let start = hash as usize & table_mask;
        // The odd step visits distinct positions in the power-of-two table.
        let step = ((hash >> 20) as usize & table_mask) | 1;
        (0..4).map(move |index| {
            let bit = (start + index * step) & table_mask;
            (bit / 64, 1 << (bit % 64))
        })
    }
}

impl IdHints {
    fn known(mut hints: Vec<IdHint>) -> Self {
        hints.sort_unstable();
        hints.dedup();
        Self {
            possible: Some(hints.into()),
            generated: None,
        }
    }

    fn captured(
        ids: Arc<[IdHint]>,
        lines: Range<usize>,
        batch_bytes: u64,
        max_hints: usize,
    ) -> Self {
        // Absolute line IDs are possible for all records in this batch.
        let digests = if lines.len() <= max_hints {
            let mut digests: Vec<_> = lines.clone().map(line_hint).collect();
            digests.sort_unstable();
            GeneratedDigests::Exact(digests.into_boxed_slice())
        } else {
            GeneratedDigests::Filter {
                batch_bytes,
                filter: OnceLock::new(),
            }
        };
        Self {
            possible: Some(ids),
            generated: Some(GeneratedIds { lines, digests }),
        }
    }

    pub fn cached_hint_count(&self) -> usize {
        match &self.generated {
            Some(generated) => match &generated.digests {
                GeneratedDigests::Exact(digests) => digests.len(),
                GeneratedDigests::Filter { .. } => 0,
            },
            None => self.possible.as_ref().map_or(0, |possible| possible.len()),
        }
    }

    fn may_have_digest(&self, hint: IdHint) -> bool {
        self.possible
            .as_ref()
            .is_none_or(|hints| hints.binary_search(&hint).is_ok())
    }

    fn may_have_line(&self, line: Option<usize>) -> bool {
        line.zip(self.generated.as_ref())
            .is_some_and(|(line, generated)| generated.lines.contains(&line))
    }

    pub fn may_have_id(&self, hint: IdHint, id: &str) -> bool {
        self.may_have_digest(hint) || self.may_have_line(generated_line(id))
    }

    pub fn may_match_cursor(&self, hints: CursorHints) -> bool {
        self.may_have_digest(hints.exact)
            || self.may_have_line(hints.line)
            || hints.short.is_some_and(|hint| {
                self.may_have_digest(hint)
                    || self
                        .generated
                        .as_ref()
                        .is_some_and(|generated| generated.may_have_digest(hint))
            })
    }
}

fn generated_line(id: &str) -> Option<usize> {
    let number = id.strip_prefix("line-")?;
    let line = number.parse().ok()?;
    (number == "0"
        || number
            .as_bytes()
            .first()
            .is_some_and(|digit| matches!(digit, b'1'..=b'9')))
    .then_some(line)
}

fn line_hint(line: usize) -> IdHint {
    #[cfg(test)]
    tests::LINE_HASHES.with(|hashes| hashes.set(hashes.get() + 1));
    IdHint::new(&line_id(line))
}

/// A cursor can name an exact ID or the digest of an ID.
#[derive(Clone, Copy)]
pub struct CursorHints {
    exact: IdHint,
    line: Option<usize>,
    short: Option<IdHint>,
}

impl CursorHints {
    pub fn new(before: &str) -> Self {
        Self {
            exact: IdHint::new(before),
            line: generated_line(before),
            short: before
                .as_bytes()
                .try_into()
                .ok()
                .filter(|_| is_short_cursor(before))
                .map(IdHint),
        }
    }
}

/// The short wire cursor also serves as a membership hint for an exact ID.
/// Replay confirms both matches, including collisions and hidden records.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct IdHint([u8; CURSOR_DIGITS]);

impl IdHint {
    pub fn new(id: &str) -> Self {
        Self(cursor_digits(id))
    }
}

const ID_RECORD_BYTES: u64 = 256 * 1024;
const MAX_EXPLICIT_HINTS: usize = 64 * 1024;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Boundary {
    position: Position,
    ids: usize,
    unindexed: usize,
}

impl Boundary {
    fn capture_ids(&mut self, bytes: Option<&[u8]>, ids: &mut Vec<IdHint>) {
        let start = ids.len();
        if !bytes.is_some_and(|bytes| capture_explicit_ids(bytes, self.position.line, ids)) {
            ids.truncate(start);
            self.unindexed += 1;
        }
        self.ids = ids.len();
    }
}

/// Replay reads explicit IDs from JSON string values under "id" keys.
/// Find the possible values without parsing their surrounding records.
fn capture_explicit_ids(bytes: &[u8], line: usize, ids: &mut Vec<IdHint>) -> bool {
    const KEY: &[u8] = br#""id""#;
    const ESCAPED_KEY: &[u8] = br"\u006";

    // An escaped ASCII spelling of either letter in "id" starts with
    // this escape. Use the identity decoder for that uncommon shape.
    if byte_positions(bytes, b'6').any(|offset| bytes[..=offset].ends_with(ESCAPED_KEY)) {
        let Ok(record) = serde_json::from_slice::<IdentityRecord<'_>>(bytes) else {
            return false;
        };
        return record
            .hint(line)
            .is_none_or(|hint| push_explicit(ids, hint));
    }
    for offset in byte_positions(bytes, b'"') {
        let Some(after) = bytes[offset..].strip_prefix(KEY) else {
            continue;
        };
        let after = after.trim_ascii_start();
        let Some(value) = after.strip_prefix(b":").map(<[u8]>::trim_ascii_start) else {
            continue;
        };
        if value.starts_with(b"\"") {
            let Some(Ok(id)) = serde_json::Deserializer::from_slice(value)
                .into_iter::<Cow<'_, str>>()
                .next()
            else {
                return false;
            };
            if !id.is_empty() && !push_explicit(ids, IdHint::new(&id)) {
                return false;
            }
        }
    }
    true
}

fn byte_positions(bytes: &[u8], byte: u8) -> impl Iterator<Item = usize> {
    let mut offset = 0;
    std::iter::from_fn(move || {
        let remaining = &bytes[offset..];
        if remaining.is_empty() {
            return None;
        }
        // SAFETY: The slice holds exactly the readable bytes passed to
        // memchr. A non-null result points to a matching byte in that slice.
        let found =
            unsafe { libc::memchr(remaining.as_ptr().cast(), byte.into(), remaining.len()) };
        if found.is_null() {
            offset = bytes.len();
            return None;
        }
        let position = found.addr() - bytes.as_ptr().addr();
        offset = position + 1;
        Some(position)
    })
}

fn push_explicit(ids: &mut Vec<IdHint>, hint: IdHint) -> bool {
    if ids.len() == MAX_EXPLICIT_HINTS {
        return false;
    }
    ids.push(hint);
    true
}

pub(super) fn read_record(
    reader: &mut impl BufRead,
    limit: u64,
    head: &mut Vec<u8>,
) -> std::io::Result<(u64, bool)> {
    let prefix = (&mut *reader).take(limit).read_until(b'\n', head)? as u64;
    if prefix == 0 {
        return Err(short_read());
    }
    let rest = if head.ends_with(b"\n") || prefix < limit {
        0
    } else {
        reader.skip_until(b'\n')? as u64
    };
    Ok((prefix + rest, rest == 0))
}

// Serde skips content, arguments and output while reading only the fields
// that can supply an ID. Unfamiliar shapes leave the batch unindexed.
#[derive(Deserialize)]
struct IdentityRecord<'a> {
    #[serde(rename = "type", default, borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    payload: Option<IdentityPayload<'a>>,
}

impl IdentityRecord<'_> {
    fn hint(self, line: usize) -> Option<IdHint> {
        let payload = self.payload.unwrap_or_default();
        let explicit = match RecordKind::of(Some(&self.kind), Some(&payload.kind)) {
            RecordKind::Message | RecordKind::AgentMessage => payload.id,
            RecordKind::Item => payload.item.and_then(|item| item.id),
            RecordKind::RawCall
            | RecordKind::PatchApplied
            | RecordKind::Aborted
            | RecordKind::Error
            | RecordKind::Compacted => None,
            RecordKind::TurnEnd if payload.error.is_some() => None,
            RecordKind::TurnStart
            | RecordKind::TurnEnd
            | RecordKind::RawOutput
            | RecordKind::GoalUpdated
            | RecordKind::Other => return None,
        };
        Some(match explicit.as_deref().filter(|id| !id.is_empty()) {
            Some(id) => IdHint::new(id),
            None => line_hint(line),
        })
    }
}

#[derive(Default, Deserialize)]
struct IdentityPayload<'a> {
    #[serde(rename = "type", default, borrow)]
    kind: Cow<'a, str>,
    id: Option<String>,
    item: Option<IdentityItem>,
    error: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct IdentityItem {
    id: Option<String>,
}

/// What a rollout has of a turn after what began it.
pub struct After {
    /// Oldest first.
    pub items: Vec<Item>,
    /// The conversation's counts as of the turn's last response, as a live
    /// one reports them.
    pub usage: Usage,
    /// Whether Codex completed the turn with an answer. One that failed, was
    /// stopped or never ended did not.
    pub answered: bool,
    /// Whether Codex stopped the turn, as it does when asked to.
    pub stopped: bool,
}

#[derive(Default)]
struct RestOfTurn {
    bytes: u64,
    usage: Usage,
    answered: bool,
    stopped: bool,
}

/// Reads on in `reader` to the end of the turn under way there: what ended
/// it, the start of another, or the last whole record.
fn rest_of_turn(reader: &mut impl BufRead) -> std::io::Result<RestOfTurn> {
    let mut turn = RestOfTurn::default();
    let mut failed = false;
    let mut line = Vec::new();
    loop {
        line.clear();
        let bytes = reader.read_until(b'\n', &mut line)?;
        if bytes == 0 || !line.ends_with(b"\n") {
            return Ok(turn);
        }
        let before = turn.bytes;
        turn.bytes += bytes as u64;
        // Most records are long and none of these.
        if !std::str::from_utf8(&line).is_ok_and(|line| line.contains("\"event_msg\"")) {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        let payload = &record["payload"];
        if payload["type"] == "token_count" {
            if payload["info"].is_object() {
                turn.usage = usage(&payload["info"]);
            }
            continue;
        }
        match RecordKind::of(record["type"].as_str(), payload["type"].as_str()) {
            RecordKind::TurnEnd => {
                let answer = payload["last_agent_message"].as_str().unwrap_or_default();
                turn.answered =
                    !failed && !payload["error"].is_object() && !answer.trim().is_empty();
                return Ok(turn);
            }
            RecordKind::Aborted => {
                turn.stopped = true;
                return Ok(turn);
            }
            RecordKind::TurnStart => {
                turn.bytes = before;
                return Ok(turn);
            }
            RecordKind::Error => failed = true,
            _ => {}
        }
    }
}

/// The counts of a `token_count` record.
fn usage(info: &Value) -> Usage {
    let (total, last) = (&info["total_token_usage"], &info["last_token_usage"]);
    let count = |value: &Value| value.as_u64().unwrap_or(0);
    Usage {
        input_tokens: count(&total["input_tokens"]),
        output_tokens: count(&total["output_tokens"]),
        context_tokens: count(&last["total_tokens"]),
        context_limit: count(&info["model_context_window"]),
        ..Usage::default()
    }
}

fn starts_turn(line: &[u8]) -> bool {
    // The prefilter can miss an escaped spelling. Only a match confirmed by
    // the replay parser can start a new batch.
    std::str::from_utf8(line).is_ok_and(|line| line.contains("\"task_started\""))
        && serde_json::from_slice::<Value>(line).is_ok_and(|record| {
            record["type"] == "event_msg" && record["payload"]["type"] == "task_started"
        })
}

/// Whether the record in `line` begins a turn or ends one, if either, and when
/// Codex wrote it, in Unix milliseconds.
fn turn_boundary(line: &[u8]) -> Option<(bool, Option<u64>)> {
    // Most records are long and neither.
    let text = std::str::from_utf8(line).ok()?;
    if !["\"task_started\"", "\"task_complete\"", "\"turn_aborted\""]
        .iter()
        .any(|kind| text.contains(kind))
    {
        return None;
    }
    let record: Value = serde_json::from_str(text).ok()?;
    let kind = RecordKind::of(record["type"].as_str(), record["payload"]["type"].as_str());
    let begins = match kind {
        RecordKind::TurnStart => true,
        RecordKind::TurnEnd | RecordKind::Aborted => false,
        _ => return None,
    };
    Some((begins, super::super::recorded_at(&record)))
}

fn short_read() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::UnexpectedEof,
        "The Codex rollout changed during a read",
    )
}

enum RecordKind {
    Message,
    AgentMessage,
    TurnStart,
    TurnEnd,
    RawCall,
    RawOutput,
    Item,
    PatchApplied,
    Aborted,
    Error,
    Compacted,
    GoalUpdated,
    Other,
}

impl RecordKind {
    fn of(kind: Option<&str>, payload: Option<&str>) -> Self {
        match (kind, payload) {
            (Some("response_item"), Some("message")) => Self::Message,
            (Some("response_item"), Some("agent_message")) => Self::AgentMessage,
            (Some("event_msg"), Some("task_started")) => Self::TurnStart,
            (Some("event_msg"), Some("task_complete")) => Self::TurnEnd,
            (Some("response_item"), Some("function_call" | "custom_tool_call")) => Self::RawCall,
            (Some("response_item"), Some("function_call_output" | "custom_tool_call_output")) => {
                Self::RawOutput
            }
            (Some("event_msg"), Some("item_completed")) => Self::Item,
            (Some("event_msg"), Some("patch_apply_end")) => Self::PatchApplied,
            (Some("event_msg"), Some("turn_aborted")) => Self::Aborted,
            (Some("event_msg"), Some("error")) => Self::Error,
            (Some("event_msg"), Some("thread_goal_updated")) => Self::GoalUpdated,
            (Some("compacted"), _) => Self::Compacted,
            _ => Self::Other,
        }
    }
}

fn line_id(line: usize) -> String {
    format!("line-{line}")
}

pub(super) fn open(path: &Path) -> Result<(File, Metadata), String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    crate::secure_file::reject_symlink_components(path).map_err(|error| error.to_string())?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| format!("Cannot open the Codex rollout: {error}"))?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err("The Codex rollout must be a regular file".into());
    }
    Ok((file, metadata))
}

/// An opening prompt for a resumed thread whose newest history page doesn't
/// reach its start. Read only the account's exact rollout and stop at the first
/// user text that names the conversation.
pub(super) fn opening_title(home: &Path, id: &str) -> Option<crate::chat::OpeningTitle> {
    opening_title_at(&crate::agent::codex_rollout(home, id).ok()?, id)
}

/// [`opening_title`] from the rollout at `path`.
pub(super) fn opening_title_at(path: &Path, id: &str) -> Option<crate::chat::OpeningTitle> {
    let rollout = Rollout::open_records(path).ok()?;
    if rollout.thread.as_deref() != Some(id) {
        return None;
    }
    let mut reader = BufReader::new(rollout.span(0, rollout.bytes().min(OPENING_BYTES)));
    let mut line = Vec::new();
    let mut long_goal_asked = false;
    let mut fallback = None;
    loop {
        line.clear();
        if (&mut reader)
            .take(OPENING_RECORD_BYTES)
            .read_until(b'\n', &mut line)
            .ok()?
            == 0
        {
            return fallback;
        }
        if !line.ends_with(b"\n") {
            reader.skip_until(b'\n').ok()?;
            continue;
        }
        if ![
            b"\"user\"".as_slice(),
            b"\"UserMessage\"",
            b"\"user_message\"",
            b"\"thread_goal_updated\"",
        ]
        .iter()
        .any(|kind| line.windows(kind.len()).any(|window| window == *kind))
        {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        let payload = &record["payload"];
        let text = match (record["type"].as_str(), payload["type"].as_str()) {
            (Some("response_item"), Some("message")) => match spoken(payload, rollout.paginated) {
                Some((Role::User, content)) if asks_long_goal(&content) => {
                    long_goal_asked = true;
                    continue;
                }
                Some((Role::User, ItemContent::Text { text, .. })) => text,
                _ => continue,
            },
            (Some("event_msg"), Some("thread_goal_updated")) if long_goal_asked => {
                let Some(goal) = long_goal(payload) else {
                    continue;
                };
                long_goal_asked = false;
                goal
            }
            (Some("event_msg"), Some("user_message")) => {
                payload["message"].as_str().unwrap_or_default().to_owned()
            }
            (Some("event_msg"), Some("item_completed"))
                if payload["item"]["type"] == "UserMessage" =>
            {
                content_text(&payload["item"]["content"])
            }
            _ => continue,
        };
        if let Some(title) = crate::chat::OpeningTitle::from_text(&text) {
            if !title.provisional() {
                return Some(title);
            }
            fallback.get_or_insert(title);
        }
    }
}

/// Tail window scanned for the latest `update_plan` call when a rollout is large.
const PLAN_TAIL_BYTES: u64 = 8 * 1024 * 1024;

/// Recovers the plan Codex last published in the rollout for `id`, when its
/// last turn changed it. Used when reopening or resuming a conversation,
/// so the pinned plan card shows what it would have shown live: a turn that
/// ends without touching the plan puts it away, so a plan from an earlier
/// turn stays put away.
pub(super) fn last_turn_plan(home: &Path, id: &str) -> Option<Vec<crate::chat::PlanStep>> {
    let path = crate::agent::codex_rollout(home, id)
        .or_else(|_| crate::agent::codex_archived_rollout(home, id))
        .ok()?;
    last_turn_plan_at(&path, Some(id))
}

/// [`last_turn_plan`] from the rollout at `path`.
pub(super) fn last_turn_plan_at(
    path: &Path,
    expected_id: Option<&str>,
) -> Option<Vec<crate::chat::PlanStep>> {
    let rollout = Rollout::open_records(path).ok()?;
    if expected_id.is_some() && rollout.thread.as_deref() != expected_id {
        return None;
    }
    let len = rollout.bytes();
    let start = len.saturating_sub(PLAN_TAIL_BYTES);
    let mut scan = BufReader::new(rollout.span(start, len - start));
    let mut line = Vec::new();
    if start > 0 {
        // Skip the partial first line when seeking into the middle of a large file.
        scan.skip_until(b'\n').ok()?;
    }

    let mut plan = super::super::saved_plan::SavedPlan::default();
    loop {
        line.clear();
        let read = (&mut scan)
            .take(OPENING_RECORD_BYTES)
            .read_until(b'\n', &mut line)
            .ok()?;
        if read == 0 {
            return plan.pinned();
        }
        if !line.ends_with(b"\n") && read as u64 >= OPENING_RECORD_BYTES {
            scan.skip_until(b'\n').ok()?;
            continue;
        }
        if starts_turn(&line) {
            plan.turn_started();
            continue;
        }
        if ![b"\"update_plan\"".as_slice(), b"\"plan_update\"".as_slice()]
            .iter()
            .any(|needle| line.windows(needle.len()).any(|w| w == *needle))
        {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if let Some(steps) = plan_from_record(&record) {
            plan.publish(steps);
        }
    }
}

fn plan_from_record(record: &Value) -> Option<Vec<crate::chat::PlanStep>> {
    let payload = &record["payload"];
    match (record["type"].as_str(), payload["type"].as_str()) {
        (Some("response_item"), Some("function_call"))
            if payload["name"].as_str() == Some("update_plan") =>
        {
            let parsed = match &payload["arguments"] {
                Value::String(raw) => serde_json::from_str::<Value>(raw).ok()?,
                other => other.clone(),
            };
            extract_explicit_plan(&parsed)
        }
        (Some("response_item"), Some("custom_tool_call"))
            if payload["name"].as_str() == Some("update_plan") =>
        {
            let parsed = match &payload["input"] {
                Value::String(raw) => serde_json::from_str::<Value>(raw).ok()?,
                other => other.clone(),
            };
            extract_explicit_plan(&parsed)
        }
        (Some("event_msg"), Some("plan_update")) => extract_explicit_plan(payload),
        _ => None,
    }
}

fn extract_explicit_plan(value: &Value) -> Option<Vec<crate::chat::PlanStep>> {
    if value.is_array() || value["plan"].is_array() || value["steps"].is_array() {
        Some(super::plan_steps(value))
    } else {
        None
    }
}

#[cfg(test)]
fn parse(reader: impl Read) -> Vec<Item> {
    parse_from(reader, 0, false, &Stops::default())
}

/// The items of [`parse_rows`], under the IDs they have in the rollout.
fn parse_from(reader: impl Read, first_line: usize, paginated: bool, stops: &Stops) -> Vec<Item> {
    parse_rows(reader, first_line, paginated, stops, None)
        .into_iter()
        .map(|(_, item)| item)
        .collect()
}

/// Parses rollout lines in one pass, the first of them line `first_line`, into
/// items, each with the line it was read from. What was said is read from the
/// items of a `paginated` rollout. A line Codex is still writing, or one this
/// version does not understand, is skipped rather than failing the
/// conversation. `live_ids` sees every record on the way.
fn parse_rows(
    reader: impl Read,
    first_line: usize,
    paginated: bool,
    stops: &Stops,
    mut live_ids: Option<&mut LiveIds>,
) -> Vec<(usize, Item)> {
    let mut items = Vec::new();
    // The line of each of `items`.
    let mut lines = Vec::new();
    // Raw calls no item in their turn describes, each with its place in `items`.
    let mut raw_tools = Vec::new();
    let mut turn = RawTurn::default();
    // Codex records a message steered into a turn in that turn, after what
    // the agent had done by then. Outside a turn, as in a fork's copy of its
    // parent's history before the first start, no message is known to have
    // joined one under way.
    let mut placing = TurnWork::default();
    // Where in `items` a goal waits for the text Codex left out.
    let mut goal_without_text = None;
    let mut reader = BufReader::new(reader);
    let mut text = Vec::new();
    for line in first_line.. {
        text.clear();
        if !reader
            .read_until(b'\n', &mut text)
            .is_ok_and(|bytes| bytes != 0)
        {
            break;
        }
        let Ok(record) = serde_json::from_slice::<Value>(&text) else {
            continue;
        };
        let at = || super::super::recorded_at(&record);
        let payload = &record["payload"];
        let line_id = || line_id(line);
        let item = |id: String, (role, content): (Role, ItemContent)| Item {
            id,
            role,
            content,
            started_at: None,
            at: at(),
        };
        let failure = |error: &Value| {
            let content = ItemContent::Text {
                text: error_report(error),
                thinking: false,
                phase: Phase::Commentary,
            };
            let mut failure = item(line_id(), (Role::System, content));
            mark_provider_error(Provider::Codex, &mut failure);
            failure
        };
        let kind = RecordKind::of(record["type"].as_str(), payload["type"].as_str());
        if let Some(ids) = &mut live_ids {
            ids.observe(line, &kind, payload);
        }
        match kind {
            RecordKind::Message => {
                if let Some(entry) = spoken(payload, paginated) {
                    if asks_long_goal(&entry.1) {
                        goal_without_text = Some(items.len());
                    }
                    let id = payload["id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .map_or_else(line_id, str::to_owned);
                    let mut entry = item(id, entry);
                    placing.place_item(&mut entry, false);
                    items.push(entry);
                }
            }
            RecordKind::AgentMessage => {
                if let Some(entry) = agent_message(payload) {
                    let id = payload["id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .map_or_else(line_id, str::to_owned);
                    let mut entry = item(id, entry);
                    placing.place_item(&mut entry, false);
                    items.push(entry);
                }
            }
            RecordKind::TurnStart => {
                turn.finish(&mut raw_tools);
                placing.begin();
            }
            // What failed a turn is saved in the record of its end alone.
            RecordKind::TurnEnd => {
                placing = TurnWork::default();
                if payload["error"].is_object() {
                    items.push(failure(&payload["error"]));
                }
            }
            RecordKind::RawCall => {
                let call = (
                    Role::Assistant,
                    ItemContent::Tool {
                        name: payload["name"].as_str().unwrap_or("tool").into(),
                        input: value_text(payload.get("arguments").unwrap_or(&payload["input"])),
                        output: String::new(),
                        status: ToolStatus::Succeeded,
                    },
                );
                if let Some(id) = payload["call_id"].as_str().filter(|id| !id.is_empty()) {
                    turn.call_ids.insert(id.to_owned(), turn.calls.len());
                }
                placing.work();
                turn.calls.push(RawCall {
                    at: items.len(),
                    line,
                    item: item(line_id(), call),
                    call_id: payload["call_id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned),
                    represented: false,
                    finished: false,
                    opaque_exec: payload["type"] == "custom_tool_call" && payload["name"] == "exec",
                    // Codex offers its own under these names, or under none,
                    // which it also calls "functions".
                    own: matches!(
                        payload["namespace"].as_str().unwrap_or_default(),
                        "" | "functions" | "multi_agent_v1" | "collaboration"
                    ),
                    returned: None,
                });
            }
            RecordKind::RawOutput => turn.output(payload),
            RecordKind::Item => {
                turn.record(&payload["item"]);
                let explicit = payload["item"]["id"].as_str().filter(|id| !id.is_empty());
                if payload["item"]["type"] == "FileChange" && !turn.edited(explicit) {
                    continue;
                }
                let recorded = &payload["item"];
                let entry = match recorded["type"].as_str() {
                    Some("UserMessage") if paginated => {
                        said(Role::User, &recorded["content"], &Value::Null)
                    }
                    Some("AgentMessage") if paginated => {
                        said(Role::Assistant, &recorded["content"], &recorded["phase"])
                    }
                    Some("Plan") if paginated => {
                        said(Role::Assistant, &recorded["text"], &Value::Null)
                    }
                    _ => turn_item(recorded),
                };
                if let Some(mut entry) = entry
                    && turn.shows(recorded, &entry.1)
                {
                    terminals::show_as_stopped(&mut entry.1, || {
                        explicit.is_some_and(|id| stops.commands.contains(id))
                    });
                    let id = explicit.map_or_else(line_id, str::to_owned);
                    let mut entry = item(id, entry);
                    placing.place_item(&mut entry, false);
                    items.push(entry);
                }
            }
            // A Codex that recorded no turn items for edits recorded each
            // applied patch as this event, under its call's ID.
            // An event naming no file leaves the call to show itself.
            RecordKind::PatchApplied
                if payload["changes"]
                    .as_object()
                    .is_some_and(|changes| !changes.is_empty()) =>
            {
                let call = payload["call_id"].as_str().filter(|id| !id.is_empty());
                turn.record(&serde_json::json!({"type": "FileChange", "id": call}));
                if turn.edited(call) {
                    let status = match payload["status"].as_str() {
                        Some(_) => item_status(payload),
                        None if payload["success"] == false => ToolStatus::Failed,
                        None => ToolStatus::Succeeded,
                    };
                    let changes = recorded_changes(&payload["changes"]);
                    items.push(item(
                        line_id(),
                        (Role::Assistant, ItemContent::Changes { changes, status }),
                    ));
                }
            }
            RecordKind::PatchApplied => {}
            // The turn was stopped: the same quiet marker a live stop leaves,
            // saying who stopped it where cagents knows. Any other reason is
            // news, and names itself.
            // Either ends the turn, as a live stop does.
            RecordKind::Aborted if payload["reason"].as_str() == Some("interrupted") => {
                placing = TurnWork::default();
                let mut marker = Item {
                    at: at(),
                    ..crate::chat::stopped_notice(line_id())
                };
                // The marker keeps the rollout's line as its ID, so that it
                // stays in place; who stopped it was kept by the live one's.
                if let Some(turn) = payload["turn_id"].as_str() {
                    if stops.updated_turns.contains(turn) {
                        crate::chat::explain_stop(
                            &mut marker,
                            crate::chat::STOPPED_BY_UPDATE_NOTICE,
                        );
                    } else if let Some(cause) = stops.causes.get(&super::stopped_id(turn)) {
                        crate::chat::attribute_stop(&mut marker, cause);
                    }
                }
                items.push(marker);
            }
            RecordKind::Aborted => {
                placing = TurnWork::default();
                items.push(item(
                    line_id(),
                    (
                        Role::System,
                        notice(
                            "Turn interrupted",
                            payload["reason"].as_str().unwrap_or_default(),
                        ),
                    ),
                ))
            }
            RecordKind::Error => items.push(failure(payload)),
            // Modern summaries are encrypted for the model; older ones are text.
            RecordKind::Compacted => items.push(item(
                line_id(),
                (
                    Role::System,
                    notice(
                        crate::chat::COMPACTED_NOTICE,
                        payload["message"].as_str().unwrap_or_default(),
                    ),
                ),
            )),
            RecordKind::GoalUpdated => {
                if let Some(index) = goal_without_text
                    && let Some(goal) = long_goal(payload)
                    && let ItemContent::Text { text, .. } = &mut items[index].content
                {
                    *text = goal;
                    goal_without_text = None;
                }
            }
            RecordKind::Other => {}
        }
        // A record adds at most one item.
        lines.resize(items.len(), line);
    }
    turn.finish(&mut raw_tools);
    let mut rows = Vec::with_capacity(items.len() + raw_tools.len());
    let mut raw_tools = raw_tools.into_iter().peekable();
    for (index, row) in lines.into_iter().zip(items).enumerate() {
        while let Some((_, tool)) = raw_tools.next_if(|(at, _)| *at == index) {
            rows.push(tool);
        }
        rows.push(row);
    }
    rows.extend(raw_tools.map(|(_, tool)| tool));
    rows
}

/// One turn's raw tool calls. Codex writes a raw call for every tool the
/// model invokes, and a writer that records tool turn items also records the
/// same work as richer `item_completed` items, though not one for one: a
/// single `exec` call can run several commands. Each raw call is superseded
/// only by an item recording that invocation's work in the same turn. Calls
/// no item describes keep their original positions, including all calls in
/// turns written by an older Codex, replayed from a parent thread, or
/// interrupted before a tool item completed. Turns begin at `task_started`;
/// an interrupted turn ends at the next one.
#[derive(Default)]
struct RawTurn {
    calls: Vec<RawCall>,
    call_ids: HashMap<String, usize>,
    /// The calls whose edits this turn has shown. Codex records an edit once,
    /// as a turn item or as an event, but showing it twice would count it
    /// twice.
    edits: HashSet<String>,
}

struct RawCall {
    at: usize,
    line: usize,
    item: Item,
    call_id: Option<String>,
    represented: bool,
    finished: bool,
    opaque_exec: bool,
    /// Whether the call may have been one of Codex's own to another agent,
    /// rather than an MCP server's of the same name.
    own: bool,
    /// What it answered, whole, where it was such a call.
    returned: Option<String>,
}

impl RawCall {
    fn matches(&self, kind: Recorded, item: &Value) -> bool {
        let ItemContent::Tool { name, .. } = &self.item.content else {
            return false;
        };
        superseded_by(name) == Some(kind)
            || (kind == Recorded::SubAgentActivity
                && match item["kind"].as_str() {
                    Some("started") => name == "spawn_agent",
                    Some("interacted") => {
                        matches!(name.as_str(), "send_message" | "followup_task")
                    }
                    Some("interrupted") => {
                        matches!(name.as_str(), "interrupt_agent" | "stop_agent")
                    }
                    _ => false,
                })
            || (kind == Recorded::McpToolCall
                && item["tool"].as_str().is_some_and(|tool| {
                    name.strip_suffix(tool)
                        .is_some_and(|prefix| prefix.ends_with("__"))
                }))
    }
}

impl RawCall {
    /// The call as the chat shows it, with its place and then its line: one to
    /// another agent says what it did, as it did live.
    fn shown(mut self) -> (usize, (usize, Item)) {
        if self.own
            && let ItemContent::Tool {
                name,
                input,
                status: ToolStatus::Succeeded,
                ..
            } = &self.item.content
            && let Some((role, content)) =
                recorded_agents::call(name, input, self.returned.as_deref())
        {
            self.item.role = role;
            self.item.content = content;
        }
        (self.at, (self.line, self.item))
    }
}

impl RawTurn {
    /// Whether the edit `call` made is new to this turn, noting it if so.
    fn edited(&mut self, call: Option<&str>) -> bool {
        call.is_none_or(|call| self.edits.insert(call.to_owned()))
    }

    fn output(&mut self, payload: &Value) {
        let Some(index) = payload["call_id"]
            .as_str()
            .and_then(|id| self.call_ids.get(id))
        else {
            return;
        };
        let call = &mut self.calls[*index];
        call.finished = true;
        if let ItemContent::Tool {
            name,
            input,
            output,
            status,
        } = &mut call.item.content
        {
            let text = value_text(&payload["output"]);
            if call.own && recorded_agents::call(name, input, None).is_some() {
                call.returned = Some(text.clone());
            }
            // Codex's reply to a model that named a tool it doesn't have,
            // which nothing ran: a failure, said in the reader's words.
            if ["unsupported call: ", "unsupported custom tool call: "]
                .iter()
                .any(|prefix| text.trim().strip_prefix(prefix) == Some(name.as_str()))
            {
                *output = crate::chat::protocol::unknown_tool("Codex", name);
                *status = ToolStatus::Failed;
            } else {
                *output = bounded(&text);
            }
        }
    }

    fn record(&mut self, item: &Value) {
        let recorded = match item["type"].as_str() {
            Some("CommandExecution") => Recorded::CommandExecution,
            Some("FileChange") => Recorded::FileChange,
            Some("ImageView") => Recorded::ImageView,
            Some("WebSearch") => Recorded::WebSearch,
            Some("CollabAgentToolCall") => Recorded::CollabAgentToolCall,
            Some("SubAgentActivity") => Recorded::SubAgentActivity,
            Some("McpToolCall") => Recorded::McpToolCall,
            _ => return,
        };
        // Direct tool items carry their invocation's call_id as their id.
        // Identical inputs and concurrent calls must still remain distinct.
        if let Some(id) = item["id"].as_str().filter(|id| !id.is_empty())
            && let Some(index) = self.call_ids.get(id)
            && let Some(call) = self.calls.get_mut(*index)
            && call.matches(recorded, item)
        {
            call.represented = true;
            return;
        }
        // Older raw calls can lack IDs; code-mode exec children have their
        // own IDs without a parent link. Only a unique preceding candidate
        // can account for that work. Keep all wrappers as candidates, even
        // after an output: a yielded cell can still finish a child later.
        // Attribute a unique candidate regardless of output order; finish
        // decides whether its children can replace it.
        let mut candidates = self.calls.iter_mut().filter(|call| {
            call.matches(recorded, item) && (call.call_id.is_none() || call.opaque_exec)
        });
        if let Some(call) = candidates.next()
            && candidates.next().is_none()
        {
            call.represented = true;
        }
    }

    /// Whether to show `item` as `content`. Some items come of one call or
    /// of none, and then have its ID: the call is left out for one that says
    /// what it did, and stays instead of one that doesn't, as a tool's without
    /// its output, which may follow as the call's.
    fn shows(&mut self, item: &Value, content: &ItemContent) -> bool {
        if !matches!(
            item["type"].as_str(),
            Some("DynamicToolCall" | "ImageGeneration" | "Extension")
        ) {
            return true;
        }
        let Some(index) = item["id"].as_str().and_then(|id| self.call_ids.get(id)) else {
            return true;
        };
        let call = &mut self.calls[*index];
        let says = match content {
            ItemContent::Tool { output, .. } if item["type"] == "DynamicToolCall" => {
                !output.is_empty()
            }
            ItemContent::Tool {
                name,
                input,
                output,
                ..
            } => name != kind_name(item) || !input.is_empty() || !output.is_empty(),
            ItemContent::WebSearch { query, results } => !query.is_empty() || !results.is_empty(),
            _ => true,
        };
        if says {
            call.represented = true;
        } else if let ItemContent::Tool { status: ended, .. } = content
            && let ItemContent::Tool { status, .. } = &mut call.item.content
        {
            *status = *ended;
        }
        says
    }

    /// Ends this turn, keeping each raw call no turn item describes.
    fn finish(&mut self, kept: &mut Vec<(usize, (usize, Item))>) {
        self.call_ids.clear();
        self.edits.clear();
        kept.extend(
            std::mem::take(&mut self.calls)
                .into_iter()
                // A child can finish while its opaque wrapper is still
                // running more work. Only the wrapper's own output lets
                // its attributed children replace it.
                .filter(|call| !call.represented || (call.opaque_exec && !call.finished))
                .map(RawCall::shown),
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Recorded {
    CommandExecution,
    FileChange,
    ImageView,
    WebSearch,
    CollabAgentToolCall,
    SubAgentActivity,
    McpToolCall,
}

/// Whether `content` is a `/goal` whose text is yet to be read.
fn asks_long_goal(content: &ItemContent) -> bool {
    matches!(content, ItemContent::Text { text, .. } if text == LONG_GOAL)
}

/// [`message`], where that says what was said. A `paginated` rollout has items
/// for that, but none for a goal the person set.
fn spoken(payload: &Value, paginated: bool) -> Option<(Role, ItemContent)> {
    let sets_goal = || {
        payload["role"] == "user"
            && matches!(
                goal_record(&content_text(&payload["content"])),
                Some(GoalRecord::Asked(_) | GoalRecord::AskedLong)
            )
    };
    (!paginated || sets_goal())
        .then(|| message(payload))
        .flatten()
}

/// A person's or the agent's message. Developer instructions and the
/// context Codex injects as user messages are not part of the conversation,
/// but a goal the person set is, as the `/goal` a live chat shows.
fn message(payload: &Value) -> Option<(Role, ItemContent)> {
    let role = match payload["role"].as_str()? {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        _ => return None,
    };
    let mut text = content_text(&payload["content"]);
    if role == Role::User {
        match goal_record(&text) {
            Some(GoalRecord::Asked(goal)) => text = goal,
            Some(GoalRecord::AskedLong) => text = LONG_GOAL.into(),
            Some(GoalRecord::Hidden) => return None,
            None if HARNESS_CONTEXT
                .iter()
                .any(|opening| text.trim_start().starts_with(opening)) =>
            {
                return None;
            }
            None => {}
        }
    }
    worded(role, text, &payload["phase"])
}

/// The words of a message that a person or the agent is known to have said.
fn said(role: Role, content: &Value, phase: &Value) -> Option<(Role, ItemContent)> {
    worded(role, content_text(content), phase)
}

fn worded(role: Role, text: String, phase: &Value) -> Option<(Role, ItemContent)> {
    if text.trim().is_empty() {
        return None;
    }
    Some((
        role,
        ItemContent::Text {
            text,
            thinking: false,
            phase: if phase == "commentary" {
                Phase::Commentary
            } else {
                Phase::Final
            },
        },
    ))
}

/// A message between a Codex thread and its own subagents. Its text opens
/// with a header naming the kind and sender; a payload Codex encrypted for
/// the model has no readable body.
fn agent_message(payload: &Value) -> Option<(Role, ItemContent)> {
    let text = content_text(&payload["content"]);
    let (header, body) = text.split_once("Payload:\n").unwrap_or(("", text.as_str()));
    let kind = if header.contains("Message Type: FINAL_ANSWER") {
        DeliveryKind::Report
    } else {
        DeliveryKind::Message
    };
    let author = payload["author"].as_str().unwrap_or_default();
    let from = author.rsplit('/').next().unwrap_or(author);
    Some((
        Role::User,
        ItemContent::Delivery {
            kind,
            from: if from.is_empty() { "a subagent" } else { from }.into(),
            sender: String::new(),
            summary: String::new(),
            body: body.trim().to_owned(),
        },
    ))
}

/// The turn-item kind that records a raw tool's work:
/// - CommandExecution: shell, container.exec, local_shell, shell_command,
///   exec_command, exec, write_stdin, unified_exec.
/// - FileChange: apply_patch.
/// - ImageView: view_image.
/// - WebSearch: web_search.
/// - CollabAgentToolCall: spawn_agent, send_input, wait, wait_agent,
///   close_agent, resume_agent.
///
/// A SubAgentActivity item also supersedes the call it records: spawn_agent
/// for one of kind "started", send_message or followup_task for "interacted"
/// and interrupt_agent or stop_agent for "interrupted".
/// A tool of a client's or an extension's supersedes the call it has the ID of.
/// An McpToolCall supersedes raw names ending in "__" + its tool name,
/// with or without an mcp__ prefix. RawTurn handles these additional rules.
/// Every other name, including update_plan and sleep, has no superseding
/// kind. Keeping an unknown call twice is safer than hiding work that no
/// item describes.
fn superseded_by(raw_name: &str) -> Option<Recorded> {
    match raw_name {
        "shell" | "container.exec" | "local_shell" | "shell_command" | "exec_command" | "exec"
        | "write_stdin" | "unified_exec" => Some(Recorded::CommandExecution),
        "apply_patch" => Some(Recorded::FileChange),
        "view_image" => Some(Recorded::ImageView),
        "web_search" => Some(Recorded::WebSearch),
        "spawn_agent" | "send_input" | "wait" | "wait_agent" | "close_agent" | "resume_agent" => {
            Some(Recorded::CollabAgentToolCall)
        }
        _ => None,
    }
}

/// How a recorded step ended. A rollout holds items once they are complete.
fn item_status(item: &Value) -> ToolStatus {
    super::step_status(item["status"].as_str(), true)
}

/// A path as the file system knows it: Codex records some as `file://` URIs.
fn recorded_path(path: &Value) -> String {
    let path = path.as_str().unwrap_or_default();
    path.starts_with("file://")
        .then(|| url::Url::parse(path).ok()?.to_file_path().ok())
        .flatten()
        .and_then(|path| path.into_os_string().into_string().ok())
        // How Codex writes a path it can't put in a URI.
        .filter(|path| !path.contains('\0'))
        .unwrap_or_else(|| path.strip_prefix("file://").unwrap_or(path).to_owned())
}

/// An MCP call, named as the live chat names it: by the app it went through
/// or its server, and then its tool.
fn mcp_call(item: &Value) -> ItemContent {
    let named = |key: &str| item[key].as_str().filter(|name| !name.trim().is_empty());
    let tool = named("actionName")
        .or_else(|| named("tool"))
        .unwrap_or("tool");
    let error = item["error"]["message"].as_str();
    ItemContent::Tool {
        name: match named("appName").or_else(|| named("server")) {
            Some(server) => format!("{server} / {tool}"),
            None => tool.to_owned(),
        },
        input: super::arguments(&item["arguments"]),
        output: match error {
            Some(error) => bounded(error),
            None => bounded(&content_text(&item["result"]["content"])),
        },
        status: if error.is_some() || item["result"]["isError"] == true {
            ToolStatus::Failed
        } else {
            item_status(item)
        },
    }
}

/// The edits a `FileChange` item or a `patch_apply_end` event records, keyed
/// by the path Codex read. An update gives its patch, and names where it
/// moved the file, if it did; an added or deleted file gives its content,
/// which becomes the patch adding or removing it, as a live change's does.
///
/// The patches one edit keeps are bounded as a live item is. Past
/// [`EDIT_PATCHES`], a change keeps its path and kind without its patch, as
/// every change did before rollouts were read for patches.
fn recorded_changes(changes: &Value) -> Vec<FileChange> {
    let Some(changes) = changes.as_object() else {
        return Vec::new();
    };
    let mut budget = EDIT_PATCHES;
    changes
        .iter()
        .map(|(path, change)| {
            let text = |key: &str| change[key].as_str().unwrap_or_default();
            let (path, kind, diff, pre_dropped) = match change["type"].as_str() {
                Some("add") => {
                    let content = text("content");
                    if content.len() > budget {
                        (path.clone(), ChangeKind::Added, String::new(), true)
                    } else {
                        (
                            path.clone(),
                            ChangeKind::Added,
                            super::content_patch("", content),
                            false,
                        )
                    }
                }
                Some("delete") => {
                    let content = text("content");
                    if content.len() > budget {
                        (path.clone(), ChangeKind::Deleted, String::new(), true)
                    } else {
                        (
                            path.clone(),
                            ChangeKind::Deleted,
                            super::content_patch(content, ""),
                            false,
                        )
                    }
                }
                _ => {
                    let (path, kind) = match change["move_path"].as_str() {
                        Some(moved) if !moved.is_empty() => {
                            (moved.to_owned(), ChangeKind::Renamed { from: path.clone() })
                        }
                        _ => (path.clone(), ChangeKind::Updated),
                    };
                    let raw = text("unified_diff");
                    if raw.len() > budget {
                        (path, kind, String::new(), true)
                    } else {
                        (path, kind, raw.to_owned(), false)
                    }
                }
            };
            let (diff, patch_too_large) = if pre_dropped {
                (String::new(), true)
            } else {
                match budget.checked_sub(diff.len()) {
                    Some(left) => {
                        budget = left;
                        (diff, false)
                    }
                    None => (String::new(), true),
                }
            };
            FileChange {
                lines: crate::chat::LineOrigin::File,
                path,
                kind,
                diff,
                patch_too_large,
            }
        })
        .collect()
}

fn turn_item(item: &Value) -> Option<(Role, ItemContent)> {
    let status = || item_status(item);
    let content = match item["type"].as_str()? {
        // In a rollout that isn't paginated, messages are read from the
        // response items, which also hold the history a fork replays. An
        // agent's message there has its plan too.
        "UserMessage" | "AgentMessage" | "Plan" => return None,
        "Reasoning" => return None,
        "CommandExecution" => {
            let working_directory = recorded_path(&item["cwd"]);
            let (action, mut label) = super::command_intent(&item["parsed_cmd"]);
            // A live chat is told the whole path of the file read.
            if action == CommandAction::Read && !label.is_empty() {
                let path = Path::new(&working_directory).join(&label);
                label = path.to_string_lossy().into_owned();
            }
            ItemContent::Command {
                label,
                command: command_line(&item["command"]),
                working_directory,
                action,
                status: status(),
                exit_code: item["exit_code"]
                    .as_i64()
                    .and_then(|code| i32::try_from(code).ok()),
                duration_ms: Duration::deserialize(&item["duration"])
                    .ok()
                    .and_then(|duration| u64::try_from(duration.as_millis()).ok()),
                output: bounded(&terminal_output::display(
                    item["aggregated_output"]
                        .as_str()
                        .unwrap_or_default()
                        .into(),
                )),
            }
        }
        "FileChange" => ItemContent::Changes {
            changes: recorded_changes(&item["changes"]),
            status: status(),
        },
        "McpToolCall" => mcp_call(item),
        "CollabAgentToolCall" | "SubAgentActivity" => return recorded_agents::item(item),
        "WebSearch" => ItemContent::WebSearch {
            query: item["query"].as_str().unwrap_or_default().into(),
            results: Vec::new(),
        },
        "ImageView" => {
            let path = recorded_path(&item["path"]);
            ItemContent::Image {
                description: super::image_file_name(&path).unwrap_or_default().into(),
                path,
                reference: None,
                steered: false,
            }
        }
        // The `compacted` record that accompanies it carries any summary.
        "ContextCompaction" => return None,
        // The agent gives the review's result in the message after it.
        "ExitedReviewMode" => return None,
        "EnteredReviewMode" => {
            let reviewed = item["user_facing_hint"]
                .as_str()
                .filter(|hint| !hint.trim().is_empty())
                .unwrap_or("Code review");
            return said(Role::System, &reviewed.into(), &Value::Null);
        }
        "HookPrompt" => return as_live(item, "hookPrompt"),
        "FunctionCallOutput" => return as_live(item, "functionCallOutput"),
        "ImageGeneration" => return as_live(item, "imageGeneration"),
        "DynamicToolCall" => ItemContent::Tool {
            name: item["tool"].as_str().unwrap_or("tool").into(),
            input: super::arguments(&item["arguments"]),
            output: match item["error"].as_str() {
                Some(error) => bounded(error),
                None => bounded(&content_text(&item["content_items"])),
            },
            status: if item["success"] == false {
                ToolStatus::Failed
            } else {
                status()
            },
        },
        "Extension" => match item["kind"].as_str() {
            Some("image_gen.generation") => return as_live(item, "imageGeneration"),
            Some("clock.sleep") if item["durationMs"].is_u64() => return as_live(item, "sleep"),
            Some("web.search") => return as_live(item, "webSearch"),
            _ => named(item),
        },
        _ => named(item),
    };
    Some((Role::Assistant, content))
}

/// An item this version can't read, which still shows that something ran.
fn named(item: &Value) -> ItemContent {
    ItemContent::Tool {
        name: kind_name(item).into(),
        input: String::new(),
        output: String::new(),
        status: item_status(item),
    }
}

/// Codex's name for what kind of item it is.
fn kind_name(item: &Value) -> &str {
    match item["type"].as_str() {
        Some("Extension") => item["kind"].as_str().unwrap_or("extension"),
        kind => kind.unwrap_or_default(),
    }
}

/// An item as the live chat shows one of type `kind`, which is the same item
/// but for how Codex spells some of its fields.
fn as_live(item: &Value, kind: &str) -> Option<(Role, ItemContent)> {
    let mut live = item.clone();
    let fields = live.as_object_mut()?;
    for (recorded, live) in [
        ("revised_prompt", "revisedPrompt"),
        ("saved_path", "savedPath"),
    ] {
        if let Some(value) = fields.remove(recorded) {
            fields.insert(live.into(), value);
        }
    }
    fields.insert("type".into(), kind.into());
    let Ok(mut shown) = super::parse_item(&live, true, "") else {
        return Some((Role::Assistant, named(item)));
    };
    let mut shown = shown.pop()?;
    if let ItemContent::Tool { output, .. } = &mut shown.content {
        *output = bounded(output);
    }
    Some((shown.role, shown.content))
}

fn notice(summary: &str, body: &str) -> ItemContent {
    ItemContent::Delivery {
        kind: DeliveryKind::Notice,
        from: String::new(),
        sender: String::new(),
        summary: summary.into(),
        body: body.into(),
    }
}

/// Text parts of a content array, whatever their casing. An image is marked,
/// unless the text just before it already labels it, as `[Image 1]` does.
fn content_text(content: &Value) -> String {
    let Some(parts) = content.as_array() else {
        return content.as_str().unwrap_or_default().to_owned();
    };
    let mut texts: Vec<String> = Vec::new();
    let mut labelled = false;
    for part in parts {
        match part["type"].as_str() {
            Some("Text" | "text" | "input_text" | "inputText" | "output_text") => {
                let Some(text) = part["text"].as_str() else {
                    continue;
                };
                labelled = is_image_label(text);
                texts.push(text.to_owned());
            }
            Some(
                "Image" | "image" | "LocalImage" | "localImage" | "local_image" | "input_image"
                | "inputImage",
            ) => {
                if !std::mem::take(&mut labelled) {
                    texts.push("[image]".into());
                }
            }
            _ => labelled = false,
        }
    }
    texts.join("\n")
}

fn is_image_label(text: &str) -> bool {
    text.strip_prefix("[Image ")
        .and_then(|rest| rest.strip_suffix(']'))
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

fn bounded(text: &str) -> String {
    let mut text = text.to_owned();
    crate::agent_execution::truncate(&mut text, TOOL_OUTPUT);
    text
}

/// The script a shell wrapper runs, rather than the wrapper itself.
fn command_line(command: &Value) -> String {
    let Some(argv) = command.as_array() else {
        return command.as_str().unwrap_or_default().to_owned();
    };
    let argv: Vec<&str> = argv.iter().filter_map(Value::as_str).collect();
    match argv.as_slice() {
        [_, flag, script] if matches!(*flag, "-lc" | "-c") => (*script).to_owned(),
        _ => argv.join(" "),
    }
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::Cell;

    thread_local! {
        pub(super) static LINE_HASHES: Cell<usize> = const { Cell::new(0) };
    }

    #[test]
    fn a_saved_conversation_reads_from_its_end_one_page_at_a_time() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("rollout.jsonl");
        let mut records = String::new();
        let padding = "x".repeat(PAGE_BYTES as usize / 40);
        for turn in 0..160 {
            records.push_str("{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}\n");
            for text in [format!("Reply {turn}"), padding.clone()] {
                records.push_str(&message("assistant", &text).to_string());
                records.push('\n');
            }
        }
        std::fs::write(&path, records).unwrap();
        let whole = read(&path).unwrap();
        assert_eq!(whole.len(), 320);
        let mut pages = Pages::open(&path).unwrap();
        assert!(pages.are_several());
        let newest = pages.earlier().unwrap();
        assert!((PAGE_ITEMS..whole.len()).contains(&newest.len()));
        assert!(pages.has_earlier());
        let mut read = vec![newest];
        while pages.has_earlier() {
            read.insert(0, pages.earlier().unwrap());
        }
        assert_eq!(read.concat(), whole);
        assert!(pages.earlier().unwrap().is_empty());
    }

    /// Wherever in the file it stands, and never for what a message says.
    #[test]
    fn a_rollout_says_what_came_since_turns_were_taken_back() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("rollout.jsonl");
        let back =
            json!({"type":"event_msg","payload":{"type":"thread_rolled_back","num_turns":1}})
                .to_string();
        let quoted = message("user", &back).to_string();
        let said = message("user", "Hello").to_string();
        for before in [0, 1, 256 * 1024 - back.len() / 2, 600 * 1024] {
            for (record, taken) in [(&back, true), (&quoted, false)] {
                let padding = "x".repeat(before);
                for (saved, items) in [
                    (format!("{padding}\n{said}\n{record}\n"), 0),
                    (format!("{record}\n{padding}\n{record}\n{said}\n"), 1),
                    (format!("{record}\n{said}\n{padding}\n{said}\n"), 2),
                ] {
                    std::fs::write(&path, saved).unwrap();
                    let rollout = Rollout::open(&path).unwrap();
                    assert_eq!(
                        (rollout.since_turns_were_taken_back().unwrap()).map(|items| items.len()),
                        taken.then_some(items),
                        "{before}: {record}"
                    );
                }
            }
        }
    }

    /// As the live chat tells them, from the same command on the app-server.
    #[test]
    fn a_saved_command_keeps_what_it_did_and_how_long_it_took() {
        let shown = |command: &str, parsed: Value, actions: Value| {
            let saved = json!({"type":"CommandExecution","id":"c1","status":"completed",
                "command":["/bin/bash","-lc",command],"cwd":"file:///repo","parsed_cmd":parsed,
                "aggregated_output":"out","exit_code":0,"duration":{"secs":72,"nanos":350_999_999}});
            let live = json!({"type":"commandExecution","id":"c1","status":"completed",
                "command":command,"cwd":"/repo","commandActions":actions,
                "aggregatedOutput":"out","exitCode":0,"durationMs":72_350});
            let saved = turn_item(&saved).unwrap().1;
            let live = super::super::parse_item(&live, true, "turn")
                .unwrap()
                .remove(0);
            assert_eq!(saved, live.content);
            let ItemContent::Command { action, label, .. } = saved else {
                panic!("{saved:?}");
            };
            (action, label)
        };
        assert_eq!(
            shown(
                "cat src/a.rs",
                json!([{"type":"read","cmd":"cat src/a.rs","name":"a.rs","path":"src/a.rs"}]),
                json!([{"type":"read","command":"cat src/a.rs","name":"a.rs","path":"/repo/src/a.rs"}]),
            ),
            (CommandAction::Read, "/repo/src/a.rs".into())
        );
        assert_eq!(
            shown(
                "rg login src",
                json!([{"type":"search","cmd":"rg login src","query":"login","path":"src"}]),
                json!([{"type":"search","command":"rg login src","query":"login","path":"src"}]),
            ),
            (CommandAction::Search, "login in src".into())
        );
        assert_eq!(
            shown(
                "ls src",
                json!([{"type":"list_files","cmd":"ls src","path":"src"}]),
                json!([{"type":"listFiles","command":"ls src","path":"src"}]),
            ),
            (CommandAction::List, "src".into())
        );
        assert_eq!(
            shown(
                "make",
                json!([{"type":"unknown","cmd":"make"}]),
                json!([{"type":"unknown","command":"make"}]),
            ),
            (CommandAction::Run, String::new())
        );
    }

    #[test]
    fn a_step_that_outlived_its_turn_never_shares_the_id_of_its_call() {
        let event = |payload: Value| json!({"type":"event_msg","payload":payload});
        let started = |turn: &str| event(json!({"type":"task_started","turn_id":turn}));
        let ended = |turn: &str| event(json!({"type":"task_complete","turn_id":turn}));
        let ids = |turns: &[&str]| {
            let mut records = vec![
                started("first"),
                json!({"type":"response_item","payload":{"type":"function_call",
                    "call_id":"call","name":"exec_command","arguments":"{}"}}),
                ended("first"),
            ];
            for turn in turns {
                records.extend([
                    started(turn),
                    message("assistant", &"x".repeat(PAGE_BYTES as usize)),
                    ended(turn),
                ]);
            }
            records.extend([
                started("last"),
                event(json!({"type":"item_completed","turn_id":"first","item":{
                    "type":"CommandExecution","id":"call","command":["/bin/sh","-lc","make"],
                    "cwd":"/repo","status":"completed","exit_code":0,
                    "aggregated_output":"ok"}})),
                ended("last"),
            ]);
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("rollout.jsonl");
            let records: String = records.iter().map(|record| format!("{record}\n")).collect();
            std::fs::write(&path, records).unwrap();
            let mut pages = Pages::open(&path).unwrap();
            assert!(pages.are_several());
            let mut read: Vec<Vec<String>> = Vec::new();
            while pages.has_earlier() {
                let page = pages.earlier().unwrap();
                read.insert(0, page.into_iter().map(|item| item.id).collect());
            }
            read
        };
        // Read separately, but handed over together.
        assert_eq!(
            ids(&["a"]),
            [["first/line-1", "a/line-4", "first/call"].map(str::to_owned)]
        );
        // On pages of their own.
        let pages = ids(&["a", "b", "c"]);
        assert!(pages.len() > 1);
        assert_eq!(
            pages.concat(),
            [
                "first/line-1",
                "a/line-4",
                "b/line-7",
                "c/line-10",
                "first/call"
            ]
        );
    }

    #[test]
    fn an_index_follows_a_growing_rollout_as_if_read_whole() {
        use std::io::Write as _;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("rollout.jsonl");
        let mut records = String::new();
        for turn in 0..40 {
            records.push_str("{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}\n");
            // Turns under, around and well over the size of a batch.
            for reply in 0..turn % 7 {
                let text = format!("Reply {turn}.{reply} {}", "x".repeat(turn * 5));
                records.push_str(&message("assistant", &text).to_string());
                records.push('\n');
            }
        }
        let spans = |batches: &[Batch]| {
            batches
                .iter()
                .map(|batch| (batch.start.byte, batch.start.line, batch.end.byte))
                .collect::<Vec<_>>()
        };
        std::fs::write(&path, "").unwrap();
        let mut known = Vec::new();
        // Pieces end within records as well as between them.
        for piece in records.as_bytes().chunks(701) {
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(piece)
                .unwrap();
            let rollout = Rollout::open(&path).unwrap();
            known = rollout.grown_batches(&known, 600, true).unwrap();
            assert_eq!(spans(&known), spans(&rollout.batches(600, true).unwrap()));
        }
        assert!(known.len() > 10);
    }

    #[test]
    fn a_fork_shows_what_came_before_it_and_nothing_its_parent_said_since() {
        use std::io::Write as _;
        let ids = [
            "01a1b0ba-e200-7000-8000-000000000001",
            "01a1b0ba-e200-7000-8000-000000000002",
            "01a1b0ba-e200-7000-8000-000000000003",
        ];
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap();
        let day = home.join("sessions/2026/11/06");
        std::fs::create_dir_all(&day).unwrap();
        let path = |id: &str| day.join(format!("rollout-2026-11-06T12-00-00-{id}.jsonl"));
        let turn = json!({"type":"event_msg","payload":{"type":"task_started"}});
        let plan = |step: String| {
            json!({"type":"response_item","payload":{"type":"function_call",
                "name":"update_plan","arguments":{"plan":[{"step":step,"status":"pending"}]}}})
        };
        // Each goes on from the one before, which then said something else.
        let mut base = Value::Null;
        for (index, id) in ids.iter().enumerate() {
            let kept = lines(&[
                json!({"type":"session_meta","payload":{"id":id,"history_base":base}}),
                turn.clone(),
                message("user", &format!("Fix the login test, part {index}")),
                message("assistant", &format!("Reply {index}")),
                plan(format!("Step {index}")),
            ]) + "\n";
            base = json!({"thread_id":id,"end_ordinal_exclusive":5,"end_byte_offset":kept.len()});
            let since = lines(&[turn.clone(), message("user", &format!("Aside {index}"))]);
            std::fs::write(path(id), format!("{kept}{since}\n")).unwrap();
        }
        let texts = |items: &[Item]| {
            items
                .iter()
                .filter_map(|item| match &item.content {
                    ItemContent::Text { text, .. } => Some(text.clone()),
                    ItemContent::Delivery { summary, .. } => Some(summary.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let all = read(&path(ids[2])).unwrap();
        assert_eq!(
            texts(&all),
            [
                "Fix the login test, part 0",
                "Reply 0",
                "Fix the login test, part 1",
                "Reply 1",
                "Fix the login test, part 2",
                "Reply 2",
                "Aside 2",
            ]
        );
        let mut seen = HashSet::new();
        assert!(all.iter().all(|item| seen.insert(item.id.clone())));
        assert_eq!(Pages::open(&path(ids[2])).unwrap().earlier().unwrap(), all);
        let title = opening_title_at(&path(ids[2]), ids[2]).unwrap();
        assert_eq!(
            Some(title),
            crate::chat::OpeningTitle::from_text("Fix the login test, part 0")
        );
        assert_eq!(opening_title_at(&path(ids[2]), ids[0]), None);

        // Its index goes on as the rollout grows, from the same places.
        let before = Rollout::open(&path(ids[2])).unwrap();
        let (known, ending) = (before.batches(1, true).unwrap(), before.ending().unwrap());
        assert_eq!(known.len(), 5);
        assert_eq!(ending.end(), before.bytes());
        let more = lines(&[turn, message("user", "More"), plan("Last".into())]) + "\n";
        std::fs::OpenOptions::new()
            .append(true)
            .open(path(ids[2]))
            .unwrap()
            .write_all(more.as_bytes())
            .unwrap();
        let grown = Rollout::open(&path(ids[2])).unwrap();
        assert!(grown.continues(&ending));
        let replayed: Vec<_> = grown
            .grown_batches(&known, 1, true)
            .unwrap()
            .iter()
            .flat_map(|batch| grown.replay(batch).unwrap())
            .collect();
        assert_eq!(replayed, read(&path(ids[2])).unwrap());
        assert!(last_turn_plan_at(&path(ids[2]), Some(ids[2])).is_some());

        // Without the first of them, the conversation says it lacks its start.
        std::fs::remove_file(path(ids[0])).unwrap();
        let rest = read(&path(ids[2])).unwrap();
        assert_eq!(
            texts(&rest)[..2],
            [
                "Earlier messages are not shown",
                "Fix the login test, part 1"
            ]
        );
        assert_eq!(Pages::open(&path(ids[2])).unwrap().earlier().unwrap(), rest);
    }

    #[test]
    fn a_long_finished_conversation_opens_on_its_end_and_loads_what_came_before() {
        use crate::chat::{Command, Event, Launch};
        let id = "01a1b0ba-e200-7000-8000-000000000002";
        let root = tempfile::tempdir().unwrap();
        let day = root.path().join("sessions/2026/11/06");
        std::fs::create_dir_all(&day).unwrap();
        let path = day.join(format!("rollout-2026-11-06T12-00-00-{id}.jsonl"));
        let mut records = format!(
            "{}\n",
            json!({"type":"session_meta","payload":{"id":id,"cwd":"/tmp"}})
        );
        for turn in 0..4 {
            records.push_str("{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}\n");
            for (role, text) in [
                ("user", format!("Question {turn}")),
                ("assistant", "x".repeat(PAGE_BYTES as usize)),
            ] {
                records.push_str(&message(role, &text).to_string());
                records.push('\n');
            }
        }
        std::fs::write(&path, records).unwrap();
        let mut recipe = crate::model::LaunchRecipe::shell("/tmp".into()).unwrap();
        for name in ["HOME", "CODEX_HOME"] {
            recipe
                .environment
                .insert(name.into(), root.path().to_str().unwrap().to_owned());
        }
        let launch = Launch {
            provider: crate::agent::Provider::Codex,
            recipe,
            session_id: Some(id.into()),
            draft_model: None,
        };
        let (_, mut adapter) = super::super::create_history_for_start(&launch, "Finished").unwrap();
        let mut step = adapter.initialize().unwrap();
        assert!(
            step.events
                .iter()
                .any(|event| matches!(event, Event::OpeningTitle(_)))
        );
        let mut read: Vec<Item> = Vec::new();
        let mut pages = 0;
        loop {
            let (items, has_earlier) = step
                .events
                .into_iter()
                .find_map(|event| match event {
                    Event::History {
                        items, has_earlier, ..
                    } => Some((items, has_earlier)),
                    _ => None,
                })
                .unwrap();
            read.splice(0..0, items);
            pages += 1;
            if !has_earlier {
                break;
            }
            step = adapter.command(Command::LoadEarlier).unwrap();
        }
        assert!(pages > 1);
        assert_eq!(read, super::read(&path).unwrap());
        assert!(adapter.command(Command::LoadEarlier).is_err());
    }

    #[test]
    fn short_cursor_lookups_reuse_generated_membership_after_the_digest_budget() {
        use crate::agent_execution::transcript::{cursor, matches_cursor};
        const TURN_LINES: usize = 64;
        const TURNS: usize = 8;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("rollout.jsonl");
        let mut records = String::new();
        for turn in 0..TURNS {
            records.push_str("{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}\n");
            records.push_str(&message("assistant", &format!("Reply {turn}")).to_string());
            records.push('\n');
            for _ in 2..TURN_LINES {
                records
                    .push_str("{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\"}}\n");
            }
        }
        std::fs::write(&path, records).unwrap();
        let rollout = Rollout::open(&path).unwrap();
        let batches = rollout.batches(1, true).unwrap();
        assert_eq!(batches.len(), TURNS);
        let mut budget = TURN_LINES;
        let hints: Vec<_> = batches
            .iter()
            .rev()
            .map(|batch| {
                let hints = rollout.id_hints(batch, budget).unwrap();
                budget -= hints.cached_hint_count();
                hints
            })
            .collect();
        assert_eq!(budget, 0);
        let lookup = |turn| {
            let id = line_id(turn * TURN_LINES + 1);
            let short = cursor(&id);
            let hint = CursorHints::new(&short);
            let actual = batches.iter().rev().zip(&hints).find_map(|(batch, hints)| {
                if !hints.may_match_cursor(hint) {
                    return None;
                }
                rollout
                    .replay(batch)
                    .unwrap()
                    .into_iter()
                    .find(|item| matches_cursor(&short, &item.id))
            });
            assert_eq!(actual.unwrap().id, id);
        };

        lookup(0);
        assert_eq!(LINE_HASHES.get(), TURNS * TURN_LINES);
        lookup(TURNS - 2);
        lookup(0);
        assert_eq!(LINE_HASHES.get(), TURNS * TURN_LINES);
    }

    #[test]
    fn replay_batches_keep_absolute_ids_and_tool_matches() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("rollout.jsonl");
        let turn = json!({"type":"event_msg","payload":{"type":"task_started"}});
        let raw = |name| {
            json!({"type":"response_item","payload":{
                "type":"function_call","name":"exec_command","call_id":"same","arguments":name
            }})
        };
        let output = |text| {
            json!({"type":"response_item","payload":{
                "type":"function_call_output","call_id":"same","output":text
            }})
        };
        let records = lines(&[
            // A fork's unmarked replay can include raw tools and broken rows.
            raw("parent"),
            output("parent result"),
            turn.clone(),
            raw("child"),
            json!({"type":"ignored","payload":{"type":"task_started","text":"x".repeat(9000)}}),
            output("child result"),
            json!({"type":"event_msg","payload":{"type":"item_completed","item":{
                "type":"CommandExecution","id":"same","command":"child","status":"completed"
            }}}),
            turn,
            raw("last"),
            output("last result"),
        ]);
        // Keep physical line numbers even for malformed and unterminated rows.
        let records = format!("\n{{broken\n{records}\n{{\"type\":");
        std::fs::write(&path, &records).unwrap();
        let rollout = Rollout::open(&path).unwrap();
        let batches = rollout.batches(128, true).unwrap();
        assert_eq!(batches.len(), 3);
        let indexed = batches
            .iter()
            .flat_map(|batch| {
                let items = rollout.replay(batch).unwrap();
                let hints = rollout.id_hints(batch, 100).unwrap();
                for item in &items {
                    assert!(hints.may_match_cursor(CursorHints::new(&item.id)));
                    assert!(hints.may_match_cursor(CursorHints::new(
                        &crate::agent_execution::transcript::cursor(&item.id)
                    )));
                }
                items
            })
            .collect::<Vec<_>>();
        assert_eq!(indexed, rollout.read().0);
        assert_eq!(
            indexed
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["line-2", "same", "line-10"]
        );
        assert!(
            matches!(&indexed[2].content, ItemContent::Tool {output, ..} if output == "last result")
        );
    }

    #[test]
    fn id_hints_cover_escaped_and_unindexable_records() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("rollout.jsonl");
        let turn = json!({"type":"event_msg","payload":{"type":"task_started"}});
        let escaped = r#"{"type":"response_item","payload":{"type":"mess\u0061ge","\u0069d":"esca\u0070ed","role":"assistant","content":"text"}}"#;
        // The full JSON decoder accepts a repeated key and keeps its last
        // value. The lightweight decoder rejects it and defers to replay.
        let duplicate_key = r#"{"type":"response_item","payload":{"type":"message","id":"first","id":"last","role":"assistant","content":"text"}}"#;
        let large = message("assistant", &"x".repeat(256 * 1024));
        std::fs::write(
            &path,
            format!("{turn}\n{escaped}\n{turn}\n{duplicate_key}\n{turn}\n{large}"),
        )
        .unwrap();

        let rollout = Rollout::open(&path).unwrap();
        for capture_ids in [false, true] {
            let batches = rollout.batches(1, capture_ids).unwrap();
            assert_eq!(batches.len(), 3);
            let hints = rollout
                .id_hints(&batches[0], if capture_ids { 0 } else { 100 })
                .unwrap();
            assert!(hints.may_match_cursor(CursorHints::new("escaped")));
            assert!(!hints.may_match_cursor(CursorHints::new("unrelated")));
            if capture_ids {
                let generated = crate::agent_execution::transcript::cursor("line-1");
                assert!(hints.may_match_cursor(CursorHints::new(&generated)));
                assert!(hints.may_have_id(IdHint::new("line-1"), "line-1"));
                assert!(!hints.may_have_id(IdHint::new("line-3"), "line-3"));
            }
            let hints = rollout.id_hints(&batches[1], 100).unwrap();
            assert!(hints.may_match_cursor(CursorHints::new("last")));
            assert_eq!(rollout.replay(&batches[1]).unwrap()[0].id, "last");
            assert!(
                rollout
                    .id_hints(&batches[2], 100)
                    .unwrap()
                    .possible
                    .is_none()
            );
            assert_eq!(rollout.replay(&batches[2]).unwrap()[0].id, "line-5");
        }
    }

    fn lines(records: &[Value]) -> String {
        records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn completed(item: Value) -> Value {
        json!({"timestamp":"2026-11-05T19:31:01.500Z","type":"event_msg","payload":{"type":"item_completed","item":item}})
    }

    fn message(role: &str, text: &str) -> Value {
        json!({"timestamp":"2026-11-05T19:31:01.500Z","type":"response_item","payload":{"type":"message","role":role,"content":[{"type":if role == "assistant" {"output_text"} else {"input_text"},"text":text}]}})
    }

    #[test]
    fn messages_come_from_response_items_and_tools_from_turn_items() {
        let rollout = lines(&[
            json!({"type":"session_meta","payload":{"id":"thread"}}),
            message("developer", "<permissions instructions>"),
            message("user", "# AGENTS.md instructions for /repo"),
            message("user", "<environment_context>\n  <cwd>/repo</cwd>"),
            // A forked thread replays its parent's turns before its own.
            message("user", "Replayed request"),
            json!({"type":"response_item","payload":{"type":"message","id":"msg_r","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"Replayed answer"}]}}),
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
            message("user", "Fix the login test"),
            completed(
                json!({"type":"UserMessage","id":"u1","content":[{"type":"Text","text":"Fix the login test"}]}),
            ),
            json!({"type":"response_item","payload":{"type":"reasoning","summary":[{"text":"secret plan"}]}}),
            completed(json!({"type":"Reasoning","id":"r1","summary_text":["secret plan"]})),
            json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":"wrapper-checks","name":"exec","input":"text(await tools.exec_command({cmd:`cargo test`}))"}}),
            completed(
                json!({"type":"CommandExecution","id":"c1","command":["/usr/bin/bash","-lc","cargo test login"],"cwd":"file:///repo","status":"completed","exit_code":1,"aggregated_output":"1 failed"}),
            ),
            json!({"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"wrapper-checks","output":"1 failed"}}),
            completed(
                json!({"type":"FileChange","id":"f1","changes":{"/repo/src/auth.rs":{"type":"update","unified_diff":"-a\n+b"}},"status":"completed"}),
            ),
            json!({"type":"response_item","payload":{"type":"message","id":"msg_c","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Checking the test"}]}}),
            completed(
                json!({"type":"AgentMessage","id":"a1","content":[{"type":"Text","text":"Checking the test"}],"phase":"commentary"}),
            ),
            json!({"type":"response_item","payload":{"type":"agent_message","id":"amsg_1","author":"/root/review","recipient":"/root","content":[{"type":"input_text","text":"Message Type: FINAL_ANSWER\nTask name: /root\nSender: /root/review\nPayload:\nLooks right."}]}}),
            completed(json!({"type":"ContextCompaction","id":"k1"})),
            json!({"type":"compacted","payload":{"message":"","replacement_history":[]}}),
            message("user", "[Image 1]"),
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"See this"},{"type":"input_text","text":"[Image 1]"},{"type":"input_image","image_url":"data:"}]}}),
            json!({"type":"event_msg","payload":{"type":"turn_aborted","reason":"interrupted"}}),
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"item_comp".into(),
        ]);
        let items = parse(rollout.as_bytes());
        let ids: Vec<_> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "line-4", "msg_r", "line-7", "c1", "f1", "msg_c", "amsg_1", "line-19", "line-20",
                "line-21", "line-22"
            ]
        );
        let text = |index: usize| match &items[index].content {
            ItemContent::Text { text, .. } => text.as_str(),
            other => panic!("{other:?}"),
        };
        assert_eq!((items[0].role, text(0)), (Role::User, "Replayed request"));
        assert_eq!(items[0].at, Some(1_793_907_061_500));
        assert_eq!(
            (items[1].role, text(1)),
            (Role::Assistant, "Replayed answer")
        );
        assert_eq!(text(2), "Fix the login test");
        assert!(matches!(
            &items[3].content,
            ItemContent::Command { command, exit_code: Some(1), working_directory, .. }
                if command == "cargo test login" && working_directory == "/repo"
        ));
        assert!(
            matches!(&items[4].content, ItemContent::Changes { changes, .. } if changes[0].path == "/repo/src/auth.rs")
        );
        assert!(matches!(
            &items[5].content,
            ItemContent::Text {
                phase: Phase::Commentary,
                ..
            }
        ));
        assert!(matches!(
            &items[6].content,
            ItemContent::Delivery { kind: DeliveryKind::Report, from, body, .. }
                if from == "review" && body == "Looks right."
        ));
        assert!(
            matches!(&items[7].content, ItemContent::Delivery { summary, .. } if summary == "Context compacted")
        );
        assert_eq!(text(8), "[Image 1]", "a lone label is the person's text");
        assert_eq!(
            text(9),
            "See this\n[Image 1]",
            "a labelled image is not marked twice"
        );
        assert!(crate::chat::is_stopped_notice(&items[10].content));
        // A message within a turn, after what the agent did in it, steered
        // that work. Nothing replayed before the first turn start is known
        // to have joined a turn.
        let steered: Vec<_> = items
            .iter()
            .filter(|item| item.role == Role::User)
            .map(|item| (item.id.as_str(), item.steered()))
            .collect();
        assert_eq!(
            steered,
            [
                ("line-4", false),
                ("line-7", false),
                ("amsg_1", false),
                ("line-20", true),
                ("line-21", true)
            ]
        );
        let serialized = serde_json::to_string(&items).unwrap();
        for hidden in [
            "AGENTS.md",
            "permissions",
            "environment_context",
            "secret plan",
            "exec_command",
        ] {
            assert!(!serialized.contains(hidden), "{hidden} leaked");
        }
    }

    /// What Codex records as the user message that begins a turn it takes
    /// for a goal.
    const GOAL_PROMPT: &str = "<codex_internal_context source=\"goal\">\nContinue working toward the active thread goal.\n\n<objective>\nMake the tests pass\n</objective>\n</codex_internal_context>";

    #[test]
    fn what_codex_tells_the_model_of_a_goal_is_not_the_readers() {
        let started = json!({"type":"event_msg","payload":{"type":"task_started"}});
        let complete = json!({"type":"event_msg","payload":{"type":"task_complete"}});
        // One that opens with Codex's words and goes on in the reader's.
        let about = format!("{GOAL_PROMPT}\nWhy does this show?");
        let items = parse(
            lines(&[
                started.clone(),
                message("user", GOAL_PROMPT),
                message("assistant", "Fixed the first test"),
                complete.clone(),
                started,
                message("user", GOAL_PROMPT),
                message("assistant", "Fixed the second test"),
                // The first message in a turn Codex began itself asks for
                // something new, as it does live; the next one steers.
                message("user", &about),
                message("assistant", "Looking"),
                message(
                    "user",
                    "<codex_internal_context source=\"user_goal\">\nUser set goal status: \"paused\".\n</codex_internal_context>",
                ),
                message("user", "Only the reader"),
                complete,
            ])
            .as_bytes(),
        );
        let shown: Vec<_> = items
            .iter()
            .map(|item| match &item.content {
                ItemContent::Text { text, .. } => (item.role, text.as_str(), item.steered()),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            shown,
            [
                (Role::Assistant, "Fixed the first test", false),
                (Role::Assistant, "Fixed the second test", false),
                (Role::User, about.as_str(), false),
                (Role::Assistant, "Looking", false),
                (Role::User, "Only the reader", true),
            ]
        );
    }

    fn user_goal(body: &str) -> Value {
        message(
            "user",
            &format!(
                "<codex_internal_context source=\"user_goal\">\n{body}\nUser set goal status: \"active\".\n</codex_internal_context>"
            ),
        )
    }

    fn long_user_goal() -> Value {
        user_goal("User set the goal: [objective omitted; exceeds the evidence limit].")
    }

    fn goal_updated(objective: &str) -> Value {
        json!({"type":"event_msg","payload":{"type":"thread_goal_updated","threadId":"thread","goal":{"objective":objective,"status":"active"}}})
    }

    #[test]
    fn a_goal_the_reader_set_shows_as_they_sent_it() {
        let started = json!({"type":"event_msg","payload":{"type":"task_started"}});
        let complete = json!({"type":"event_msg","payload":{"type":"task_complete"}});
        let long = "Make every test pass. ".repeat(40);
        let shown = |records: &[Value]| -> Vec<_> {
            parse(lines(records).as_bytes())
                .into_iter()
                .map(|item| {
                    let steered = item.steered();
                    match item.content {
                        ItemContent::Text { text, .. } => (item.role, text, steered),
                        other => panic!("{other:?}"),
                    }
                })
                .collect()
        };
        assert_eq!(
            shown(&[
                user_goal("User set the goal: \"Fix \\\"it\\\"\\nnow\""),
                goal_updated("Fix \"it\"\nnow"),
                started.clone(),
                message("user", GOAL_PROMPT),
                message("assistant", "On it"),
                // The goal began the turn, so this steers it, as it does live.
                message("user", "Quickly"),
                complete,
                long_user_goal(),
                // A last count for the goal it replaces is not its text.
                goal_updated("Fix \"it\"\nnow"),
                goal_updated(&long),
                started,
                message("user", "<goal_context>\nContinue\n</goal_context>"),
                message("assistant", "All pass"),
            ]),
            [
                (Role::User, "/goal Fix \"it\"\nnow".to_owned(), false),
                (Role::Assistant, "On it".to_owned(), false),
                (Role::User, "Quickly".to_owned(), true),
                (Role::User, format!("/goal {long}"), false),
                (Role::Assistant, "All pass".to_owned(), false),
            ]
        );
        assert_eq!(
            shown(&[long_user_goal()]),
            [(Role::User, LONG_GOAL.to_owned(), false)]
        );
    }

    /// A paginated rollout has an item for what was said, but not for a goal.
    #[test]
    fn a_goal_the_reader_set_shows_beside_a_paginated_rollouts_items() {
        let long = "Make every test pass. ".repeat(40);
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("rollout.jsonl");
        let records = [
            json!({"type":"session_meta","payload":{"id":"thread","history_mode":"paginated"}}),
            user_goal("User set the goal: \"Fix the login test\""),
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
            message("user", GOAL_PROMPT),
            message("assistant", "On it"),
            completed(json!({"type":"AgentMessage","id":"a1","phase":"commentary",
                "content":[{"type":"Text","text":"On it"}]})),
            message("user", "Quickly"),
            completed(json!({"type":"UserMessage","id":"u1",
                "content":[{"type":"text","text":"Quickly"}]})),
            json!({"type":"event_msg","payload":{"type":"task_complete"}}),
            long_user_goal(),
            goal_updated(&long),
        ];
        std::fs::write(&path, lines(&records) + "\n").unwrap();
        let shown: Vec<_> = read(&path)
            .unwrap()
            .into_iter()
            .map(|item| match item.content {
                ItemContent::Text { text, .. } => (item.role, text),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            shown,
            [
                (Role::User, "/goal Fix the login test".to_owned()),
                (Role::Assistant, "On it".to_owned()),
                (Role::User, "Quickly".to_owned()),
                (Role::User, format!("/goal {long}")),
            ]
        );
        assert_eq!(
            opening_title_at(&path, "thread"),
            crate::chat::OpeningTitle::from_text("/goal Fix the login test")
        );
    }

    #[test]
    fn a_goal_the_reader_set_names_the_conversation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rollout.jsonl");
        let title = |records: &[Value]| {
            let mut all = vec![json!({"type":"session_meta","payload":{"id":"thread"}})];
            all.extend_from_slice(records);
            std::fs::write(&path, lines(&all) + "\n").unwrap();
            opening_title_at(&path, "thread")
        };
        assert_eq!(
            title(&[user_goal("User set the goal: \"Fix the login test\"")]),
            crate::chat::OpeningTitle::from_text("/goal Fix the login test")
        );
        let long = "Fix the login test. ".repeat(40);
        assert_eq!(
            title(&[long_user_goal(), goal_updated(&long)]),
            crate::chat::OpeningTitle::from_text(&format!("/goal {long}"))
        );
        assert_eq!(title(&[long_user_goal()]), None);
    }

    #[test]
    fn a_goals_prompt_names_no_conversation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rollout.jsonl");
        let mut records = vec![
            json!({"type":"session_meta","payload":{"id":"thread"}}),
            message("user", GOAL_PROMPT),
        ];
        std::fs::write(&path, lines(&records) + "\n").unwrap();
        assert_eq!(opening_title_at(&path, "thread"), None);
        records.push(message("user", "Fix the login test"));
        std::fs::write(&path, lines(&records) + "\n").unwrap();
        assert_eq!(
            opening_title_at(&path, "thread"),
            crate::chat::OpeningTitle::from_text("Fix the login test")
        );
    }

    /// What Codex tells its model in the person's or the agent's name is not
    /// part of what they said, whatever it opens with.
    #[test]
    fn what_codex_told_its_model_is_nobodys_message() {
        let turn = json!({"type":"event_msg","payload":{"type":"task_started"}});
        let goal = "<codex_internal_context source=\"goal\">\nContinue working toward the goal.\n</codex_internal_context>";
        let records = [
            turn.clone(),
            message("user", "<some_later_context>\nCodex's own words"),
            message("user", "Fix this login test"),
            completed(json!({"type":"UserMessage","id":"u1","content":[
                {"type":"text","text":"Fix this login test"},
                {"type":"local_image","path":"/work/login.png"}]})),
            message(
                "assistant",
                "<proposed_plan>\nRead the test\n</proposed_plan>On it.",
            ),
            completed(json!({"type":"AgentMessage","id":"a1","phase":"commentary",
                "content":[{"type":"Text","text":"On it."}]})),
            turn,
            message("user", goal),
            message("assistant", "<agent_message_board_notification>\nA note"),
        ];
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("rollout.jsonl");
        let write = |mode: &str| {
            let meta = json!({"id":"thread","history_mode":mode});
            let mut saved = vec![json!({"type":"session_meta","payload":meta})];
            saved.extend_from_slice(&records);
            std::fs::write(&path, lines(&saved) + "\n").unwrap();
        };
        write("paginated");
        let items = read(&path).unwrap();
        let said: Vec<_> = items
            .iter()
            .map(|item| match &item.content {
                ItemContent::Text { text, phase, .. } => {
                    (item.id.as_str(), item.role, text.as_str(), *phase)
                }
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            said,
            [
                (
                    "u1",
                    Role::User,
                    "Fix this login test\n[image]",
                    Phase::Final
                ),
                ("a1", Role::Assistant, "On it.", Phase::Commentary),
            ]
        );
        assert_eq!(
            opening_title_at(&path, "thread"),
            crate::chat::OpeningTitle::from_text("Fix this login test\n[image]")
        );
        // An older rollout has only those messages, and the known openings.
        write("legacy");
        let shown = serde_json::to_string(&read(&path).unwrap()).unwrap();
        assert!(shown.contains("Fix this login test"));
        assert!(!shown.contains("Continue working toward"), "{shown}");
    }

    #[test]
    fn items_of_every_kind_say_what_they_did() {
        let raw = |name: &str, id: &str| {
            json!({"type":"response_item","payload":{"type":"function_call","name":name,
                "call_id":id,"arguments":"{}"}})
        };
        let records = [
            json!({"type":"session_meta","payload":{"id":"thread","history_mode":"paginated"}}),
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
            completed(json!({"type":"EnteredReviewMode","id":"r1",
                "target":{"type":"uncommittedChanges"},"user_facing_hint":"current changes"})),
            completed(json!({"type":"HookPrompt","id":"h1","fragments":[
                {"text":"Keep to the style guide","hookRunId":"run"}]})),
            completed(json!({"type":"HookPrompt","id":"h2","fragments":[]})),
            completed(
                json!({"type":"FunctionCallOutput","id":"o1","name":"schedule",
                "namespace":"agent","output":"Check the build"}),
            ),
            raw("lookup", "d1"),
            completed(json!({"type":"DynamicToolCall","id":"d1","tool":"lookup",
                "arguments":{"key":"A-1"},"status":"completed","success":true,
                "content_items":[{"type":"inputText","text":"Found it"}]})),
            completed(json!({"type":"DynamicToolCall","id":"d2","tool":"lookup",
                "arguments":{},"status":"failed","success":false,"error":"No such key"})),
            completed(
                json!({"type":"ImageGeneration","id":"i1","status":"completed",
                "revised_prompt":"A lighthouse","result":"cG5n","saved_path":"/work/light.png"}),
            ),
            completed(
                json!({"type":"Extension","kind":"image_gen.generation","id":"i2",
                "status":"completed","revisedPrompt":"A harbour","result":""}),
            ),
            raw("sleep", "s1"),
            completed(json!({"type":"Extension","kind":"clock.sleep","id":"s1",
                "durationMs":90_000})),
            completed(
                json!({"type":"Extension","kind":"web.search","id":"w1","query":"tides",
                "results":[{"title":"Tide tables","url":"https://example.test/tides"}]}),
            ),
            completed(json!({"type":"Plan","id":"p1","text":"Read the test"})),
            completed(json!({"type":"ExitedReviewMode","id":"r2","review_output":null})),
            completed(json!({"type":"SomethingNew","id":"n1","status":"completed"})),
        ];
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("rollout.jsonl");
        std::fs::write(&path, lines(&records) + "\n").unwrap();
        let items = read(&path).unwrap();
        let shown: Vec<_> = items
            .iter()
            .map(|item| {
                let says = match &item.content {
                    ItemContent::Text { text, .. } => text.clone(),
                    ItemContent::Tool {
                        name,
                        input,
                        output,
                        status,
                    } => {
                        assert_eq!(*status == ToolStatus::Failed, item.id == "d2");
                        format!("{name}|{input}|{output}")
                    }
                    ItemContent::Image { path, .. } => path.clone(),
                    ItemContent::WebSearch { query, results } => {
                        format!("{query}|{}", results[0].title)
                    }
                    other => panic!("{other:?}"),
                };
                (item.id.as_str(), says)
            })
            .collect();
        let expected = [
            ("r1", "current changes"),
            ("h1", "Hook context||Keep to the style guide"),
            ("o1", "schedule||Check the build"),
            ("d1", "lookup|{\"key\":\"A-1\"}|Found it"),
            ("d2", "lookup||No such key"),
            ("i1", "/work/light.png"),
            (
                "i2",
                "Image generation|A harbour|No displayable image was returned.",
            ),
            ("s1", "Wait 1m 30s||"),
            ("w1", "tides|Tide tables"),
            ("p1", "Read the test"),
            ("n1", "SomethingNew||"),
        ];
        assert_eq!(shown, expected.map(|(id, says)| (id, says.to_owned())));
    }

    #[test]
    fn a_call_stays_where_its_item_does_not_say_what_it_did() {
        let call = |id: &str| {
            json!({"type":"response_item","payload":{"type":"function_call","name":"look",
                "call_id":id,"arguments":format!("at {id}")}})
        };
        let answer = |id: &str| {
            json!({"type":"response_item","payload":{"type":"function_call_output",
                "call_id":id,"output":format!("saw {id}")}})
        };
        let extension =
            |kind: &str, id: &str| completed(json!({"type":"Extension","kind":kind,"id":id}));
        let items = parse(
            lines(&[
                json!({"type":"event_msg","payload":{"type":"task_started"}}),
                call("new"),
                extension("some.thing", "new"),
                answer("new"),
                // Without what this version reads of them.
                call("search"),
                answer("search"),
                extension("web.search", "search"),
                call("wait"),
                answer("wait"),
                extension("clock.sleep", "wait"),
                call("tool"),
                completed(json!({"type":"DynamicToolCall","id":"tool","tool":"look",
                    "arguments":"at tool","status":"failed","success":false,
                    "content_items":null})),
                answer("tool"),
                // Of no call.
                extension("some.thing", "alone"),
                extension("web.search", "lost"),
                completed(json!({"type":"EnteredReviewMode","id":"review",
                    "target":{"type":"uncommittedChanges"},"user_facing_hint":null})),
            ])
            .as_bytes(),
        );
        let shown: Vec<_> = items
            .iter()
            .map(|item| match &item.content {
                ItemContent::Tool {
                    name,
                    input,
                    output,
                    status,
                } => {
                    assert_eq!(*status == ToolStatus::Failed, input == "at tool");
                    format!("{name}|{input}|{output}")
                }
                ItemContent::Text { text, .. } => text.clone(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            shown,
            [
                "look|at new|saw new",
                "look|at search|saw search",
                "look|at wait|saw wait",
                "look|at tool|saw tool",
                "some.thing||",
                "web.search||",
                "Code review",
            ]
        );
    }

    #[test]
    fn reopened_edits_carry_their_patches() {
        let started = json!({"type":"event_msg","payload":{"type":"task_started"}});
        let apply = |call: &str| json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":call,"name":"apply_patch","input":"*** Begin Patch"}});
        let rollout = lines(&[
            started.clone(),
            apply("edit"),
            completed(
                json!({"type":"FileChange","id":"edit","status":"completed","changes":{
                    "/repo/src/auth.rs":{"type":"update","unified_diff":"@@ -1 +1 @@\n-a\n+b\n","move_path":null},
                    "/repo/src/old.rs":{"type":"update","unified_diff":"@@ -2 +2 @@\n-c\n+d\n","move_path":"/repo/src/new.rs"},
                    "/repo/src/fresh.rs":{"type":"add","content":"fn fresh() {}\n"},
                    "/repo/fix.patch":{"type":"add","content":"@@ -1 +1 @@\n-a\n+b\n"},
                    "/repo/src/gone.rs":{"type":"delete","content":"gone"}
                }}),
            ),
            // A Codex that recorded no turn items for edits recorded each
            // applied patch as an event, under its call's ID.
            started.clone(),
            apply("older"),
            json!({"type":"event_msg","payload":{"type":"patch_apply_end","call_id":"older","turn_id":"t","stdout":"","stderr":"","success":true,"status":"completed","changes":{
                "/repo/README.md":{"type":"update","unified_diff":"@@ -1 +1,2 @@\n # Title\n+More\n","move_path":null}
            }}}),
            apply("refused"),
            json!({"type":"event_msg","payload":{"type":"patch_apply_end","call_id":"refused","stdout":"","stderr":"","success":false,"changes":{
                "/repo/src/lib.rs":{"type":"add","content":"x\n"}
            }}}),
            // An edit recorded both ways is shown once.
            started,
            apply("twice"),
            json!({"type":"event_msg","payload":{"type":"patch_apply_end","call_id":"twice","success":true,"status":"completed","changes":{
                "/repo/a.rs":{"type":"add","content":"a\n"}
            }}}),
            completed(
                json!({"type":"FileChange","id":"twice","status":"completed","changes":{
                    "/repo/a.rs":{"type":"add","content":"a\n"}
                }}),
            ),
        ]);
        let items = parse(rollout.as_bytes());
        let edits: Vec<_> = items
            .iter()
            .map(|item| match &item.content {
                ItemContent::Changes { changes, status } => (item.id.as_str(), *status, {
                    let mut changes = changes
                        .iter()
                        .map(|change| {
                            (
                                change.path.as_str(),
                                change.kind.clone(),
                                change.diff.as_str(),
                            )
                        })
                        .collect::<Vec<_>>();
                    changes.sort_by_key(|change| change.0);
                    changes
                }),
                other => panic!("only the edits remain, not {other:?}"),
            })
            .collect();
        let renamed = ChangeKind::Renamed {
            from: "/repo/src/old.rs".into(),
        };
        assert_eq!(
            edits,
            [
                (
                    "edit",
                    ToolStatus::Succeeded,
                    vec![
                        (
                            "/repo/fix.patch",
                            ChangeKind::Added,
                            "@@ -0,0 +1,3 @@\n+@@ -1 +1 @@\n+-a\n++b\n"
                        ),
                        (
                            "/repo/src/auth.rs",
                            ChangeKind::Updated,
                            "@@ -1 +1 @@\n-a\n+b\n"
                        ),
                        (
                            "/repo/src/fresh.rs",
                            ChangeKind::Added,
                            "@@ -0,0 +1,1 @@\n+fn fresh() {}\n"
                        ),
                        (
                            "/repo/src/gone.rs",
                            ChangeKind::Deleted,
                            "@@ -1,1 +0,0 @@\n-gone\n"
                        ),
                        ("/repo/src/new.rs", renamed, "@@ -2 +2 @@\n-c\n+d\n"),
                    ]
                ),
                (
                    "line-5",
                    ToolStatus::Succeeded,
                    vec![(
                        "/repo/README.md",
                        ChangeKind::Updated,
                        "@@ -1 +1,2 @@\n # Title\n+More\n"
                    )]
                ),
                (
                    "line-7",
                    ToolStatus::Failed,
                    vec![(
                        "/repo/src/lib.rs",
                        ChangeKind::Added,
                        "@@ -0,0 +1,1 @@\n+x\n"
                    )]
                ),
                (
                    "line-10",
                    ToolStatus::Succeeded,
                    vec![("/repo/a.rs", ChangeKind::Added, "@@ -0,0 +1,1 @@\n+a\n")]
                ),
            ]
        );
    }

    #[test]
    fn an_event_naming_no_file_leaves_its_call_and_a_later_item_shown() {
        let call = |id: &str| json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":id,"name":"apply_patch","input":"*** Begin Patch"}});
        let rollout = lines(&[
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
            call("bare"),
            json!({"type":"event_msg","payload":{"type":"patch_apply_end","call_id":"bare","success":true}}),
            call("later"),
            json!({"type":"event_msg","payload":{"type":"patch_apply_end","call_id":"later","success":true,"changes":{}}}),
            completed(
                json!({"type":"FileChange","id":"later","status":"completed","changes":{
                    "/repo/a.rs":{"type":"add","content":"a\n"}
                }}),
            ),
        ]);
        let items = parse(rollout.as_bytes());
        assert!(
            matches!(&items[0].content, ItemContent::Tool { name, .. } if name == "apply_patch")
        );
        assert!(
            matches!(&items[1].content, ItemContent::Changes { changes, .. } if changes[0].path == "/repo/a.rs")
        );
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn an_edit_keeps_its_patches_only_within_its_bound() {
        let large = format!("@@ -0,0 +1 @@\n+{}\n", "x".repeat(EDIT_PATCHES));
        let rollout = lines(&[completed(
            json!({"type":"FileChange","id":"edit","status":"completed","changes":{
                "/repo/a.rs":{"type":"update","unified_diff":"@@ -1 +1 @@\n-a\n+b\n","move_path":null},
                "/repo/b.rs":{"type":"update","unified_diff":large,"move_path":null}
            }}),
        )]);
        let items = parse(rollout.as_bytes());
        let ItemContent::Changes { changes, .. } = &items[0].content else {
            panic!("an edit");
        };
        let diffs: Vec<_> = changes
            .iter()
            .map(|change| {
                (
                    change.path.as_str(),
                    change.diff.as_str(),
                    change.patch_too_large,
                )
            })
            .collect();
        assert_eq!(
            diffs,
            [
                ("/repo/a.rs", "@@ -1 +1 @@\n-a\n+b\n", false),
                ("/repo/b.rs", "", true)
            ]
        );
    }

    #[test]
    fn a_turn_an_update_stopped_is_not_the_persons_stop() {
        let stopped = |turn: &str| json!({"type":"event_msg","payload":{"type":"turn_aborted","reason":"interrupted","turn_id":turn}});
        let rollout = lines(&[stopped("theirs"), stopped("updated"), stopped("later")]);
        let stops = Stops {
            updated_turns: HashSet::from(["updated".to_owned()]),
            ..Stops::default()
        };
        let items = parse_from(rollout.as_bytes(), 0, false, &stops);
        let mut expected = parse(rollout.as_bytes());
        assert!(crate::chat::explain_stop(
            &mut expected[1],
            crate::chat::STOPPED_BY_UPDATE_NOTICE
        ));
        assert_eq!(items, expected);
    }

    /// An agent closed the conversation it had started while its turn ran.
    /// Codex records that as it records the person's Stop, so the rollout
    /// says who did only as cagents kept it.
    #[test]
    fn a_turn_an_agent_stopped_is_read_back_as_its_stop() {
        let rollout = concat!(
            r#"{"timestamp":"2026-12-26T23:21:16.169Z","ordinal":65,"type":"event_msg","payload":{"type":"turn_aborted","root_turn_id":"01a2b4a7-baad-7f32-8c09-1fa5391ca575","turn_id":"01a2b4a7-baad-7f32-8c09-1fa5391ca575","reason":"interrupted","started_at":1798327220,"completed_at":1798327276,"duration_ms":55258}}"#,
            "\n",
            r#"{"timestamp":"2026-12-26T23:22:16.169Z","type":"event_msg","payload":{"type":"turn_aborted","turn_id":"unknown","reason":"interrupted"}}"#,
            "\n",
        );
        let agent = crate::chat::StopCause::agent("astra-coordinator");
        let stops = Stops {
            causes: [(
                super::super::stopped_id("01a2b4a7-baad-7f32-8c09-1fa5391ca575"),
                agent.clone(),
            )]
            .into(),
            ..Stops::default()
        };
        let items = parse_from(rollout.as_bytes(), 0, false, &stops);
        assert_eq!(items.len(), 2);
        assert_eq!(crate::chat::stop_cause(&items[0].content), Some(agent));
        assert!(matches!(
            &items[0].content,
            ItemContent::Delivery { summary, .. } if summary == "astra-coordinator stopped this turn"
        ));
        // A stop nobody kept an account of is no one's, not the person's.
        assert!(crate::chat::is_unattributed_stop(&items[1]));
        assert_eq!(crate::chat::stop_cause(&items[1].content), None);
    }

    #[test]
    fn a_command_stopped_here_is_not_read_back_as_failed() {
        const THREAD: &str = "019b4f6e-0c1a-7d32-9a51-3f0c6f1e2a01";
        let root = tempfile::tempdir().unwrap();
        let home = Path::new("/home/person/.codex");
        for item in ["call_one", "exited"] {
            stopped_commands::save(root.path(), THREAD, item, home).unwrap();
        }
        let ended = |id: &str, exit_code: i32| {
            completed(
                json!({"type":"CommandExecution","id":id,"command":["bash","-lc","npm run dev"],
                "cwd":"/project","status":"failed","exit_code":exit_code,"aggregated_output":"start-one\n"}),
            )
        };
        // One stopped here, one a signal ended by itself, and one that had
        // already failed when its stop reached Codex.
        let rollout = lines(&[
            ended("call_one", -1),
            ended("call_two", -1),
            ended("exited", 1),
        ]);
        let endings = |stem_suffix: &str| {
            let name =
                format!("/sessions/2026/12/24/rollout-2026-12-24T10-00-00-{stem_suffix}.jsonl");
            let stops = Stops::of(Path::new(&name), None, Some(root.path()));
            parse_from(rollout.as_bytes(), 0, false, &stops)
                .into_iter()
                .map(|item| match item.content {
                    ItemContent::Command {
                        status, exit_code, ..
                    } => (item.id, status, exit_code),
                    other => panic!("{other:?}"),
                })
                .collect::<Vec<_>>()
        };
        let failed = |id: &str, exit_code| (id.to_owned(), ToolStatus::Failed, Some(exit_code));
        let continued = format!("{THREAD}_019b4f6e-0c1a-7d32-9a51-3f0c6f1e2a99");
        for suffix in [THREAD, continued.as_str()] {
            assert_eq!(
                endings(suffix),
                [
                    ("call_one".to_owned(), ToolStatus::Stopped, None),
                    failed("call_two", -1),
                    failed("exited", 1),
                ],
                "{suffix}"
            );
        }
        // Another conversation's stops, and a name without an ID.
        for other in ["019b4f6e-0c1a-7d32-9a51-3f0c6f1e2a02", "copy"] {
            assert_eq!(endings(other)[0], failed("call_one", -1));
        }
    }

    #[test]
    fn a_failed_turn_says_what_it_failed_on_and_can_be_found_by_it() {
        let saved = lines(&[
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
            message("user", "Run the checks"),
            json!({"type":"event_msg","payload":{"type":"task_complete","last_agent_message":null,
                "error":{"message":"Your workspace is out of credits.","codex_error_info":"usage_limit_exceeded"}}}),
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
            message("user", "Again"),
            json!({"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"Done."}}),
        ]);
        let items = parse(saved.as_bytes());
        assert_eq!(items.len(), 3);
        assert_eq!(items[1].id, "line-2");
        let live = error_report(&json!({"message":"Your workspace is out of credits.",
            "codexErrorInfo":"usageLimitExceeded","additionalDetails":null}));
        assert_eq!(
            crate::chat::failure::provider_error_text(Provider::Codex, &items[1]),
            Some(live.as_str())
        );
        let hints: Vec<_> = saved
            .lines()
            .enumerate()
            .map(|(line, record)| {
                serde_json::from_str::<IdentityRecord<'_>>(record)
                    .unwrap()
                    .hint(line)
                    .is_some()
            })
            .collect();
        assert_eq!(hints, [false, true, true, false, true, false]);
    }

    #[test]
    fn tool_turn_items_supersede_raw_calls_only_in_their_own_turn() {
        let started = json!({"type":"event_msg","payload":{"type":"task_started"}});
        let raw = |name: &str| json!({"type":"response_item","payload":{"type":"custom_tool_call","name":name,"input":name}});
        let rollout = lines(&[
            // A forked thread's replayed parent turn, interrupted mid-call.
            started.clone(),
            message("user", "Replayed request"),
            raw("replayed"),
            raw("replayed again"),
            json!({"type":"event_msg","payload":{"type":"turn_aborted","reason":"interrupted"}}),
            // A turn an older Codex wrote: raw calls alone.
            started.clone(),
            message("user", "Run the old checks"),
            raw("older"),
            message("assistant", "Old checks pass."),
            // A newer Codex resumed the same rollout and records turn items;
            // its message items come before the tool items that supersede.
            started.clone(),
            message("user", "Run the new checks"),
            completed(
                json!({"type":"UserMessage","id":"u1","content":[{"type":"Text","text":"Run the new checks"}]}),
            ),
            json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":"wrapper-checks","name":"exec","input":"run both checks"}}),
            raw("update_plan"),
            completed(
                json!({"type":"CommandExecution","id":"c1","command":"cargo test","status":"completed","exit_code":0}),
            ),
            completed(
                json!({"type":"CommandExecution","id":"c2","command":"cargo clippy","status":"completed","exit_code":0}),
            ),
            json!({"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"wrapper-checks","output":"checks passed"}}),
            raw("exec"),
            raw("spawn_agent"),
            message("assistant", "New checks pass."),
            // A turn from a Codex that records only message items keeps its
            // raw calls, as does one interrupted before a tool item completed.
            started,
            message("user", "Tidy up"),
            completed(
                json!({"type":"UserMessage","id":"u2","content":[{"type":"Text","text":"Tidy up"}]}),
            ),
            completed(json!({"type":"Reasoning","id":"r1"})),
            raw("plan"),
            completed(
                json!({"type":"AgentMessage","id":"a2","content":[{"type":"Text","text":"Tidied."}]}),
            ),
            message("assistant", "Tidied."),
        ]);
        let items = parse(rollout.as_bytes());
        let summary: Vec<String> = items
            .iter()
            .map(|item| match &item.content {
                ItemContent::Text { text, .. } => text.clone(),
                ItemContent::Tool { name, .. } => format!("tool {name}"),
                ItemContent::Command { command, .. } => format!("command {command}"),
                ItemContent::Delivery { summary, .. } => summary.clone(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            summary,
            [
                "Replayed request",
                "tool replayed",
                "tool replayed again",
                crate::chat::STOPPED_UNATTRIBUTED_NOTICE,
                "Run the old checks",
                "tool older",
                "Old checks pass.",
                "Run the new checks",
                "tool update_plan",
                "command cargo test",
                "command cargo clippy",
                "tool exec",
                "tool spawnAgent",
                "New checks pass.",
                "Tidy up",
                "tool plan",
                "Tidied.",
            ]
        );
    }

    fn tool_summary(rollout: &str) -> Vec<String> {
        parse(rollout.as_bytes())
            .into_iter()
            .map(|item| match item.content {
                ItemContent::Tool { name, .. } => format!("tool {name}"),
                ItemContent::Command { command, .. } => format!("command {command}"),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn completed_invocations_leave_other_calls_of_the_same_kind_visible() {
        for (name, item) in [
            (
                "exec_command",
                json!({"type":"CommandExecution","command":"same command","status":"completed"}),
            ),
            (
                "exec",
                json!({"type":"CommandExecution","command":"same command","status":"completed"}),
            ),
            (
                "apply_patch",
                json!({"type":"FileChange","changes":{},"status":"completed"}),
            ),
            (
                "send_input",
                json!({"type":"CollabAgentToolCall","tool":"sendInput","status":"completed"}),
            ),
            (
                "mcp__github__list_issues",
                json!({"type":"McpToolCall","tool":"list_issues","arguments":{},"status":"completed"}),
            ),
        ] {
            let raw = |id: &str| json!({"type":"response_item","payload":{"type":"function_call","call_id":id,"name":name,"arguments":"{\"cmd\":\"same command\"}"}});
            // Both invocations have identical inputs, and the second is
            // already pending when the first finishes.
            let mut item = item;
            item["id"] = "first".into();
            let rollout = lines(&[
                json!({"type":"event_msg","payload":{"type":"task_started"}}),
                raw("first"),
                raw("second"),
                completed(item.clone()),
            ]);
            let items = parse(rollout.as_bytes());
            assert_eq!(items.len(), 2, "{name}: {items:#?}");
            assert_eq!(items[0].id, "line-2", "{name}: the other call stays");
            assert_eq!(items[1].id, "first", "{name}: the completed call wins");

            item["id"] = "unrelated".into();
            let items = parse(lines(&[raw("second"), completed(item)]).as_bytes());
            assert_eq!(items.len(), 2, "{name}: different IDs cannot supersede");
        }
    }

    /// A saved step reads as it did live, whatever way Codex recorded it.
    #[test]
    fn a_saved_step_says_what_it_said_live() {
        let saved = |item: Value| turn_item(&item).unwrap().1;
        let ItemContent::Command {
            output,
            working_directory,
            ..
        } = saved(
            json!({"type":"CommandExecution","command":["bash","-lc","make"],
            "cwd":"file:///work/my%20project","status":"completed",
            "aggregated_output":"\u{1b}[32mok\u{1b}[0m\n10%\r100%"}),
        )
        else {
            panic!("not a command");
        };
        assert_eq!(output, "ok\n100%");
        assert_eq!(working_directory, "/work/my project");

        for (item, name, output, status) in [
            (
                json!({"type":"McpToolCall","server":"linear","tool":"get_issue","arguments":{},
                    "status":"failed","error":{"message":"No such issue"}}),
                "linear / get_issue",
                "No such issue",
                ToolStatus::Failed,
            ),
            (
                json!({"type":"McpToolCall","server":"codex_apps","appName":"Linear","tool":"linear_get_issue",
                    "actionName":"get_issue","arguments":{},"status":"completed",
                    "result":{"content":[{"type":"text","text":"Open"}]}}),
                "Linear / get_issue",
                "Open",
                ToolStatus::Succeeded,
            ),
            (
                json!({"type":"McpToolCall","tool":"get_issue","arguments":{},"status":"inProgress"}),
                "get_issue",
                "",
                ToolStatus::Stopped,
            ),
        ] {
            let ItemContent::Tool {
                name: shown,
                output: said,
                status: ended,
                ..
            } = saved(item)
            else {
                panic!("not a tool");
            };
            assert_eq!(
                (shown.as_str(), said.as_str(), ended),
                (name, output, status)
            );
        }

        for (status, ended) in [
            ("in_progress", ToolStatus::Stopped),
            ("interrupted", ToolStatus::Stopped),
            ("declined", ToolStatus::Denied),
            ("completed", ToolStatus::Succeeded),
        ] {
            let ItemContent::Changes { status: shown, .. } =
                saved(json!({"type":"FileChange","changes":{},"status":status}))
            else {
                panic!("not an edit");
            };
            assert_eq!(shown, ended, "{status}");
        }

        for path in ["file:///work/Screen%20shot.png", "/work/Screen shot.png"] {
            let ItemContent::Image {
                path, description, ..
            } = saved(json!({"type":"ImageView","path":path}))
            else {
                panic!("not an image");
            };
            assert_eq!(
                (path.as_str(), description.as_str()),
                ("/work/Screen shot.png", "Screen shot.png")
            );
        }
    }

    #[test]
    fn code_mode_wrapper_stays_visible_until_its_output_arrives() {
        let rollout = lines(&[
            json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":"wrapper","name":"exec","input":"run check, then migration"}}),
            completed(
                json!({"type":"CommandExecution","id":"exec-a","command":"cargo test","status":"completed"}),
            ),
        ]);
        assert_eq!(tool_summary(&rollout), ["tool exec", "command cargo test"]);
    }

    #[test]
    fn a_call_to_a_tool_codex_lacks_fails_and_says_so() {
        for (call_type, output_type, reply) in [
            (
                "function_call",
                "function_call_output",
                "unsupported call: cagents",
            ),
            (
                "custom_tool_call",
                "custom_tool_call_output",
                "unsupported custom tool call: cagents",
            ),
        ] {
            let rollout = lines(&[
                json!({"type":"response_item","payload":{"type":call_type,"call_id":"invented","name":"cagents","arguments":"{\"command\":\"reply 67218a1b hi\"}"}}),
                json!({"type":"response_item","payload":{"type":output_type,"call_id":"invented","output":reply}}),
            ]);
            let items = parse(rollout.as_bytes());
            let [item] = items.as_slice() else {
                panic!("{items:#?}")
            };
            let ItemContent::Tool { output, status, .. } = &item.content else {
                panic!("{item:#?}")
            };
            assert_eq!(output, "Codex called a tool that doesn't exist: cagents");
            assert_eq!(*status, ToolStatus::Failed);
        }
        // A tool that exists can say the same words about another one.
        let rollout = lines(&[
            json!({"type":"response_item","payload":{"type":"function_call","call_id":"real","name":"exec_command","arguments":"{}"}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"real","output":"unsupported call: cagents"}}),
        ]);
        let items = parse(rollout.as_bytes());
        assert!(matches!(
            &items[0].content,
            ItemContent::Tool { output, status: ToolStatus::Succeeded, .. } if output == "unsupported call: cagents"
        ));
    }

    #[test]
    fn code_mode_wrapper_with_output_is_replaced_by_its_completed_children() {
        for output_type in ["function_call_output", "custom_tool_call_output"] {
            let rollout = lines(&[
                json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":"wrapper","name":"exec","input":"run both checks"}}),
                completed(
                    json!({"type":"CommandExecution","id":"exec-a","command":"cargo test","status":"completed"}),
                ),
                completed(
                    json!({"type":"CommandExecution","id":"exec-b","command":"cargo clippy","status":"completed"}),
                ),
                json!({"type":"response_item","payload":{"type":output_type,"call_id":"wrapper","output":"checks passed"}}),
            ]);
            assert_eq!(
                tool_summary(&rollout),
                ["command cargo test", "command cargo clippy"],
                "{output_type}",
            );
        }
    }

    #[test]
    fn code_mode_wrapper_suppression_is_independent_of_output_and_child_order() {
        for output_type in ["function_call_output", "custom_tool_call_output"] {
            let wrapper = json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":"wrapper","name":"exec","input":"run check"}});
            let output = json!({"type":"response_item","payload":{"type":output_type,"call_id":"wrapper","output":"check passed"}});
            let child = completed(
                json!({"type":"CommandExecution","id":"exec-child","command":"cargo test","status":"completed"}),
            );
            let child_before_output =
                tool_summary(&lines(&[wrapper.clone(), child.clone(), output.clone()]));
            let output_before_child = tool_summary(&lines(&[wrapper, output, child]));
            assert_eq!(output_before_child, child_before_output, "{output_type}");
            assert_eq!(output_before_child, ["command cargo test"], "{output_type}");
        }
    }

    #[test]
    fn two_idless_calls_of_one_kind_keep_both_beside_a_completed_item() {
        let rollout = lines(&[
            json!({"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"first\"}"}}),
            json!({"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"second\"}"}}),
            completed(
                json!({"type":"CommandExecution","id":"exec-a","command":"first","status":"completed"}),
            ),
        ]);
        assert_eq!(
            tool_summary(&rollout),
            ["tool exec_command", "tool exec_command", "command first"]
        );
    }

    #[test]
    fn code_mode_completions_do_not_hide_a_later_wrapper() {
        let rollout = lines(&[
            json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":"wrapper-first","name":"exec","input":"run both checks"}}),
            completed(
                json!({"type":"CommandExecution","id":"exec-a","command":"cargo test","status":"completed"}),
            ),
            completed(
                json!({"type":"CommandExecution","id":"exec-b","command":"cargo clippy","status":"completed"}),
            ),
            json!({"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"wrapper-first","output":"checks passed"}}),
            json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":"wrapper-second","name":"exec","input":"run migration"}}),
        ]);
        assert_eq!(
            tool_summary(&rollout),
            ["command cargo test", "command cargo clippy", "tool exec"]
        );
    }

    #[test]
    fn wrapper_attribution_requires_a_unique_candidate() {
        let raw = |id: &str| json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":id,"name":"exec","input":id}});
        let command = completed(
            json!({"type":"CommandExecution","id":"exec-child","command":"cargo test","status":"completed"}),
        );
        let overlapping = lines(&[raw("first"), raw("second"), command.clone()]);
        assert_eq!(
            tool_summary(&overlapping),
            ["tool exec", "tool exec", "command cargo test"]
        );
        for output_type in ["function_call_output", "custom_tool_call_output"] {
            let finished = lines(&[
                raw("first"),
                json!({"type":"response_item","payload":{"type":output_type,"call_id":"first","output":"no commands"}}),
                command.clone(),
            ]);
            assert_eq!(tool_summary(&finished), ["command cargo test"]);

            // An output may yield while the first wrapper's child keeps
            // running. Its late completion cannot be assigned to the second.
            let yielded = lines(&[
                raw("first"),
                json!({"type":"response_item","payload":{"type":output_type,"call_id":"first","output":"still running"}}),
                raw("second"),
                command.clone(),
            ]);
            assert_eq!(
                tool_summary(&yielded),
                ["tool exec", "tool exec", "command cargo test"]
            );
        }
    }

    #[test]
    fn raw_calls_no_item_describes_stay_beside_command_items() {
        let rollout = lines(&[
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
            json!({"type":"response_item","payload":{"type":"function_call","call_id":"call-first","name":"exec_command","arguments":"{\"cmd\":\"cargo test\"}"}}),
            json!({"type":"response_item","payload":{"type":"function_call","name":"spawn_agent","arguments":"{}"}}),
            completed(
                json!({"type":"CommandExecution","id":"call-first","command":"cargo test","status":"completed","exit_code":0}),
            ),
            json!({"type":"response_item","payload":{"type":"function_call","call_id":"call-second","name":"exec_command","arguments":"{\"cmd\":\"cargo clippy\"}"}}),
            json!({"type":"response_item","payload":{"type":"function_call","name":"wait_agent","arguments":"{}"}}),
            completed(
                json!({"type":"CommandExecution","id":"call-second","command":"cargo clippy","status":"completed","exit_code":0}),
            ),
            json!({"type":"response_item","payload":{"type":"function_call","name":"update_plan","arguments":"{}"}}),
        ]);
        assert_eq!(
            tool_summary(&rollout),
            [
                "tool spawnAgent",
                "command cargo test",
                "tool wait",
                "command cargo clippy",
                "tool update_plan",
            ]
        );
    }

    #[test]
    fn subagent_activity_supersedes_only_the_spawn() {
        let rollout = lines(&[
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
            json!({"type":"response_item","payload":{"type":"function_call","name":"spawn_agent","arguments":"{}"}}),
            completed(
                json!({"type":"SubAgentActivity","id":"agent-started","kind":"started","agent_path":"/root/review"}),
            ),
            json!({"type":"response_item","payload":{"type":"function_call","name":"send_message","arguments":"{}"}}),
            json!({"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"cargo test\"}"}}),
            completed(
                json!({"type":"CommandExecution","id":"exec-checks","command":"cargo test","status":"completed","exit_code":0}),
            ),
            json!({"type":"response_item","payload":{"type":"function_call","name":"followup_task","arguments":"{}"}}),
            json!({"type":"response_item","payload":{"type":"function_call","name":"sleep","arguments":"{}"}}),
        ]);
        assert_eq!(
            tool_summary(&rollout),
            [
                "tool spawnAgent",
                "tool sendMessage",
                "command cargo test",
                "tool followupTask",
                "tool sleep",
            ]
        );
    }

    /// A message and a stop leave one row each, and one Codex did not carry
    /// out keeps the call that says why.
    #[test]
    fn each_step_with_another_agent_shows_once() {
        let call = |id: &str, name: &str, arguments: &str| json!({"type":"response_item","payload":{"type":"function_call","call_id":id,"namespace":"collaboration","name":name,"arguments":arguments}});
        let returned = |id: &str, output: &str| json!({"type":"response_item","payload":{"type":"function_call_output","call_id":id,"output":output}});
        let activity = |id: &str, kind: &str| {
            completed(
                json!({"type":"SubAgentActivity","id":id,"kind":kind,"agent_thread_id":"thread-a","agent_path":"/root/review"}),
            )
        };
        let rollout = lines(&[
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
            call(
                "a",
                "send_message",
                r#"{"target":"review","message":"gAAAA"}"#,
            ),
            activity("a", "interacted"),
            returned("a", ""),
            call("b", "wait_agent", "{}"),
            returned("b", r#"{"message":"Wait completed.","timed_out":false}"#),
            activity("turn-completed:1", "completed"),
            call("c", "interrupt_agent", r#"{"target":"review"}"#),
            activity("c", "interrupted"),
            returned("c", r#"{"previous_status":"running"}"#),
            call(
                "d",
                "followup_task",
                r#"{"target":"gone","message":"gAAAA"}"#,
            ),
            returned("d", "agent with id gone not found"),
            call("e", "stop_agent", r#"{"target":"review"}"#),
            activity("e", "interrupted"),
            returned("e", ""),
            // Another server's tool of the same name is not Codex's.
            json!({"type":"response_item","payload":{"type":"function_call","namespace":"mcp__mail","name":"send_message","arguments":"{}"}}),
        ]);
        let steps = parse(rollout.as_bytes())
            .into_iter()
            .map(|item| match item.content {
                ItemContent::Tool {
                    name,
                    input,
                    status,
                    ..
                } => (name, input, status),
                other => panic!("{other:?}"),
            })
            .collect::<Vec<_>>();
        let step = |name: &str, input: &str, status| (name.into(), input.into(), status);
        assert_eq!(
            steps,
            [
                step("sendMessage", "", ToolStatus::Succeeded),
                step("wait", "", ToolStatus::Succeeded),
                step("interruptAgent", "", ToolStatus::Succeeded),
                step("followupTask", "", ToolStatus::Failed),
                step("interruptAgent", "", ToolStatus::Succeeded),
                step("send_message", "{}", ToolStatus::Succeeded),
            ]
        );
    }

    #[test]
    fn subagent_activity_other_than_a_start_keeps_the_raw_spawn() {
        // Only a started activity renders, so only it describes the spawn.
        let rollout = lines(&[
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
            json!({"type":"response_item","payload":{"type":"function_call","name":"spawn_agent","arguments":"{}"}}),
            completed(
                json!({"type":"SubAgentActivity","id":"agent-finished","kind":"finished","agent_path":"/root/review"}),
            ),
        ]);
        assert_eq!(tool_summary(&rollout), ["tool spawnAgent"]);
    }

    #[test]
    fn an_mcp_item_supersedes_its_own_raw_call_only() {
        for prefix in ["", "mcp__"] {
            let rollout = lines(&[
                json!({"type":"event_msg","payload":{"type":"task_started"}}),
                json!({"type":"response_item","payload":{"type":"function_call","name":format!("{prefix}github__list_issues"),"arguments":"{}"}}),
                json!({"type":"response_item","payload":{"type":"function_call","name":"linear__get_issue","arguments":"{}"}}),
                completed(
                    json!({"type":"McpToolCall","id":"mcp-issues","tool":"list_issues","arguments":{},"result":{"content":[]},"status":"completed"}),
                ),
            ]);
            assert_eq!(
                tool_summary(&rollout),
                ["tool linear__get_issue", "tool list_issues"],
                "prefix {prefix:?}",
            );
        }
    }

    #[test]
    fn rollouts_without_turn_items_keep_their_raw_tool_calls_in_place() {
        let rollout = lines(&[
            message("user", "<environment_context>"),
            message("user", "Deploy it"),
            json!({"type":"event_msg","payload":{"type":"user_message","message":"Deploy it"}}),
            json!({"type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"ls\"]}"}}),
            message("assistant", "Deployed."),
            json!({"type":"event_msg","payload":{"type":"agent_message","message":"Deployed."}}),
            json!({"type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{}"}}),
            json!({"type":"compacted","payload":{"message":"Summary so far"}}),
        ]);
        let items = parse(rollout.as_bytes());
        assert_eq!(items.len(), 5, "{items:#?}");
        assert!(matches!(&items[0].content, ItemContent::Text { text, .. } if text == "Deploy it"));
        assert!(matches!(&items[1].content, ItemContent::Tool { name, .. } if name == "shell"));
        assert!(matches!(&items[2].content, ItemContent::Text { text, .. } if text == "Deployed."));
        assert!(matches!(&items[3].content, ItemContent::Tool { .. }));
        assert!(
            matches!(&items[4].content, ItemContent::Delivery { body, .. } if body == "Summary so far")
        );
    }

    #[test]
    fn raw_tool_results_reach_full_transcripts() {
        use crate::agent_execution::transcript::{Builder, Content, Query};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rollout.jsonl");
        for (call_type, output_type, input_key) in [
            ("function_call", "function_call_output", "arguments"),
            ("custom_tool_call", "custom_tool_call_output", "input"),
        ] {
            let rollout = lines(&[
                json!({"type":"event_msg","payload":{"type":"task_started"}}),
                json!({"type":"response_item","payload":{"type":call_type,"call_id":"call-one","name":"exec_command",input_key:"{\"cmd\":\"./migrate\"}"}}),
                json!({"type":"response_item","payload":{"type":output_type,"call_id":"call-one","output":"migration stopped: database connection refused"}}),
            ]);
            std::fs::write(&path, rollout).unwrap();
            let items = read(&path).unwrap();
            let mut builder = Builder::new(&Query {
                session: "saved-thread".into(),
                before: None,
                limit: 10,
                tools: true,
                full: true,
            });
            for item in items.iter().rev() {
                assert!(builder.push(item));
            }
            let (entries, earlier) = builder.finish(true).unwrap();
            assert_eq!(earlier, None);
            assert_eq!(entries.len(), 1);
            assert!(
                matches!(&entries[0].content, Content::Tool(tool)
                    if tool.name == "exec_command"
                        && tool.summary == "./migrate"
                        && tool.status == ToolStatus::Succeeded
                        && tool.output.as_ref().is_some_and(|output|
                            output.text == "migration stopped: database connection refused"
                                && output.omitted == 0)),
                "saved tool output was discarded ({call_type}): {entries:#?}"
            );
        }
    }

    #[test]
    fn raw_tool_results_match_ids_in_replayed_and_new_turns() {
        let rollout = lines(&[
            // Fork replay may precede the first task_started record.
            json!({"type":"response_item","payload":{"type":"function_call","call_id":"first","name":"exec_command","arguments":"{}"}}),
            json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":"second","name":"exec","input":"checks"}}),
            json!({"type":"response_item","payload":{"type":"function_call","name":"update_plan","arguments":"{}"}}),
            json!({"type":"response_item","payload":{"type":"function_call","call_id":"","name":"sleep","arguments":"{}"}}),
            json!({"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"second","output":"second result"}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"first","output":"first result"}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","output":"missing ID"}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"","output":"empty ID"}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"unknown","output":"unknown ID"}}),
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"first","output":"unmatched in this turn"}}),
            json!({"type":"response_item","payload":{"type":"function_call","call_id":"first","name":"exec_command","arguments":"{}"}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"first","output":"new turn result"}}),
        ]);
        let items = parse(rollout.as_bytes());
        let tools: Vec<_> = items
            .iter()
            .map(|item| match &item.content {
                ItemContent::Tool { name, output, .. } => (name.as_str(), output.as_str()),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            tools,
            [
                ("exec_command", "first result"),
                ("exec", "second result"),
                ("update_plan", ""),
                ("sleep", ""),
                ("exec_command", "new turn result"),
            ]
        );
        assert_eq!(items[0].id, "line-0");
        assert_eq!(items[4].id, "line-11");
    }

    #[test]
    fn raw_tool_results_keep_the_existing_utf8_output_bound() {
        let output = "€".repeat(TOOL_OUTPUT / 3 + 1);
        let rollout = lines(&[
            json!({"type":"response_item","payload":{"type":"function_call","call_id":"large","name":"exec_command","arguments":"{}"}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"large","output":output}}),
        ]);
        let items = parse(rollout.as_bytes());
        assert_eq!(items.len(), 1);
        assert!(matches!(&items[0].content, ItemContent::Tool { output, .. }
            if output == &"€".repeat(TOOL_OUTPUT / 3)));
    }

    #[test]
    fn raw_tool_results_preserve_richer_item_deduplication() {
        let rollout = lines(&[
            json!({"type":"response_item","payload":{"type":"function_call","call_id":"parent","name":"exec_command","arguments":"{}"}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"parent","output":"parent result"}}),
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
            json!({"type":"response_item","payload":{"type":"function_call","call_id":"child","name":"exec_command","arguments":"{}"}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"child","output":"raw wrapper result"}}),
            json!({"type":"response_item","payload":{"type":"function_call","call_id":"unmatched","name":"exec_command","arguments":"{}"}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"unmatched","output":"unmatched result"}}),
            completed(
                json!({"type":"CommandExecution","id":"child","command":"checks","status":"completed","exit_code":0,"aggregated_output":"richer result"}),
            ),
            json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":"plan","name":"update_plan","input":"plan"}}),
            json!({"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"plan","output":"plan result"}}),
        ]);
        let items = parse(rollout.as_bytes());
        assert_eq!(items.len(), 4, "{items:#?}");
        assert!(matches!(&items[0].content, ItemContent::Tool { output, .. }
            if output == "parent result"));
        assert!(
            matches!(&items[1].content, ItemContent::Tool { name, output, .. }
            if name == "exec_command" && output == "unmatched result")
        );
        assert!(
            matches!(&items[2].content, ItemContent::Command { output, .. }
            if output == "richer result")
        );
        assert!(matches!(&items[3].content, ItemContent::Tool { output, .. }
            if output == "plan result"));
    }

    #[test]
    fn the_last_turns_plan_is_recovered_and_respects_clearing() {
        use crate::chat::{PlanState, PlanStep};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-plan.jsonl");
        let content = lines(&[
            json!({"type":"session_meta","payload":{"id":"thread-plan"}}),
            json!({"type":"response_item","payload":{
                "type":"function_call",
                "call_id":"p1",
                "name":"update_plan",
                "arguments":serde_json::to_string(&json!({
                    "plan":[
                        {"step":"Inspect parser","status":"in_progress"},
                        {"step":"Write test","status":"pending"}
                    ]
                })).unwrap()
            }}),
            json!({"type":"response_item","payload":{
                "type":"custom_tool_call",
                "call_id":"p2",
                "name":"update_plan",
                "input":serde_json::to_string(&json!({
                    "plan":[
                        {"step":"Inspect parser","status":"completed"},
                        {"step":"Write test","status":"in_progress"}
                    ]
                })).unwrap()
            }}),
        ]);
        std::fs::write(&path, content).unwrap();

        assert_eq!(last_turn_plan_at(&path, Some("wrong-thread")), None);
        assert_eq!(
            last_turn_plan_at(&path, Some("thread-plan")),
            Some(vec![
                PlanStep {
                    text: "Inspect parser".into(),
                    status: PlanState::Done,
                },
                PlanStep {
                    text: "Write test".into(),
                    status: PlanState::Active,
                },
            ])
        );

        let cleared = lines(&[
            json!({"type":"session_meta","payload":{"id":"thread-plan"}}),
            json!({"type":"response_item","payload":{
                "type":"function_call",
                "call_id":"p1",
                "name":"update_plan",
                "arguments":"{\"plan\":[{\"step\":\"Old\",\"status\":\"in_progress\"}]}"
            }}),
            json!({"type":"response_item","payload":{
                "type":"function_call",
                "call_id":"p2",
                "name":"update_plan",
                "arguments":"{\"plan\":[]}"
            }}),
        ]);
        std::fs::write(&path, cleared).unwrap();
        assert_eq!(last_turn_plan_at(&path, Some("thread-plan")), None);

        // Only the last turn's plan is recovered: one an earlier turn left
        // was put away when a later turn ended without touching it.
        let turn = json!({"type":"event_msg","payload":{"type":"task_started"}});
        let plan = |step: &str| {
            json!({"type":"response_item","payload":{
                "type":"function_call",
                "name":"update_plan",
                "arguments":serde_json::to_string(&json!({
                    "plan":[{"step":step,"status":"in_progress"}]
                })).unwrap()
            }})
        };
        let meta = json!({"type":"session_meta","payload":{"id":"thread-plan"}});
        std::fs::write(
            &path,
            lines(&[meta.clone(), turn.clone(), plan("Earlier"), turn.clone()]),
        )
        .unwrap();
        assert_eq!(last_turn_plan_at(&path, Some("thread-plan")), None);
        std::fs::write(
            &path,
            lines(&[
                meta.clone(),
                turn.clone(),
                plan("Same"),
                turn.clone(),
                plan("Same"),
            ]),
        )
        .unwrap();
        assert_eq!(
            last_turn_plan_at(&path, Some("thread-plan")),
            None,
            "published again as it stood"
        );
        std::fs::write(
            &path,
            lines(&[meta, turn.clone(), plan("Earlier"), turn, plan("Latest")]),
        )
        .unwrap();
        assert_eq!(
            last_turn_plan_at(&path, Some("thread-plan")),
            Some(vec![PlanStep {
                text: "Latest".into(),
                status: PlanState::Active,
            }])
        );
    }
}
