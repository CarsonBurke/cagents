//! Reads what a conversation's transcripts gained since they were last read,
//! by this daemon or an earlier one.

use super::super::{
    store::Position,
    transcript::{Format, Found, Reader},
};
use crate::{agent::Provider, host::agent_execution::Conversation};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    fs::File,
    io::{self, BufRead as _, BufReader, Read as _},
    os::unix::fs::FileExt as _,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// The most of a file read at once, and about the most of a conversation, so
/// that a long history is read in steps.
pub(super) const STEP: usize = 8 * 1024 * 1024;
/// Longer lines hold an attached image or a huge output, not work.
const MAX_LINE: usize = 4 * 1024 * 1024;
/// A call still unanswered after this much more was written will not be, so
/// reading goes on without it. Less than a step, or it would never go on.
const UNANSWERED: usize = STEP / 2;
/// How much of what precedes a position tells whether it still does.
const BEFORE: usize = 256;
/// How long a subagent's thread that could not be found is taken as gone.
const GONE_FOR: Duration = Duration::from_secs(10 * 60);
/// Threads whose files are remembered.
const THREADS: usize = 8 * 1024;

/// What one read of a conversation found.
#[derive(Debug, Default)]
pub(super) struct Reading {
    pub found: Vec<Found>,
    /// Where to read on in each file that was read, by the name it is saved
    /// under: a thread's ID, or a Claude subagent's file.
    pub positions: BTreeMap<String, Position>,
    /// It stopped short of the end.
    pub more: bool,
}

/// Where Codex keeps each subagent's thread, `None` where it was not found.
#[derive(Default)]
pub(super) struct Threads(HashMap<String, (Option<PathBuf>, Instant)>);

impl Threads {
    fn path(&mut self, home: &Path, thread: &str) -> Option<PathBuf> {
        if let Some((path, at)) = self.0.get(thread)
            && (path.is_some() || at.elapsed() < GONE_FOR)
        {
            return path.clone();
        }
        let path = crate::agent::codex_rollout(home, thread)
            .or_else(|_| crate::agent::codex_archived_rollout(home, thread))
            .ok();
        if self.0.len() >= THREADS {
            self.0.clear();
        }
        self.0
            .insert(thread.to_owned(), (path.clone(), Instant::now()));
        path
    }
}

/// Reads `conversation` and its subagents on from `positions`.
pub(super) fn read(
    conversation: &Conversation,
    positions: &BTreeMap<String, Position>,
    threads: &mut Threads,
) -> io::Result<Reading> {
    let mut reading = Reading::default();
    let format = match conversation.provider {
        Provider::Claude => Format::Claude,
        _ => Format::Codex,
    };
    let mut files = VecDeque::from([(
        conversation.id.clone(),
        Some(conversation.transcript.clone()),
    )]);
    match format {
        Format::Claude => subagents(
            &conversation.transcript.with_extension("").join("subagents"),
            "",
            &mut files,
        ),
        Format::Codex => files.extend(
            positions
                .keys()
                .filter(|thread| **thread != conversation.id)
                .map(|thread| (thread.clone(), None)),
        ),
    }
    let mut left = STEP;
    while let Some((name, path)) = files.pop_front() {
        if left == 0 {
            reading.more = true;
            break;
        }
        let subagent = name != conversation.id;
        let Some(path) = path.or_else(|| threads.path(&conversation.home, &name)) else {
            continue;
        };
        let from = positions.get(&name).cloned().unwrap_or_default();
        let step = match step(&path, format, subagent, &from, &mut reading.found) {
            Ok(Some(step)) => step,
            Ok(None) => continue,
            Err(_) if subagent => continue,
            Err(error) => return Err(error),
        };
        left = left.saturating_sub(step.read);
        reading.more |= step.more;
        // A thread is saved as soon as it is named, so a daemon that stops
        // here still reads it.
        for thread in step.threads {
            if thread != conversation.id
                && !positions.contains_key(&thread)
                && !reading.positions.contains_key(&thread)
            {
                reading
                    .positions
                    .insert(thread.clone(), Position::default());
                files.push_back((thread, None));
            }
        }
        reading.positions.insert(name, step.position);
    }
    Ok(reading)
}

/// The transcripts Claude keeps for a conversation's subagents, at any depth
/// below `directory`: a workflow's have a directory of their own.
fn subagents(directory: &Path, prefix: &str, files: &mut VecDeque<(String, Option<PathBuf>)>) {
    let entries = std::fs::read_dir(directory).into_iter().flatten();
    for entry in entries.filter_map(Result::ok) {
        let (Ok(kind), Ok(name)) = (entry.file_type(), entry.file_name().into_string()) else {
            continue;
        };
        if kind.is_dir() {
            subagents(&entry.path(), &format!("{prefix}{name}/"), files);
        } else if kind.is_file() && name.starts_with("agent-") && name.ends_with(".jsonl") {
            files.push_back((format!("{prefix}{name}"), Some(entry.path())));
        }
    }
}

/// What one read of a file got.
struct Step {
    position: Position,
    /// How much of it needs no reading again. What follows a call that is
    /// still unanswered does, and counted, enough of that would leave no
    /// room to ever read further.
    read: usize,
    more: bool,
    threads: BTreeSet<String>,
}

/// Reads the file at `path` on from `from`, or from its start when it is no
/// longer the file that was read. `None` when it has nothing new.
fn step(
    path: &Path,
    format: Format,
    subagent: bool,
    from: &Position,
    found: &mut Vec<Found>,
) -> io::Result<Option<Step>> {
    if std::fs::metadata(path)?.len() == from.read_to {
        return Ok(None);
    }
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let size = metadata.len();
    let start = if from.read_to <= size && before(&file, from.read_to)? == from.before {
        from.read_to
    } else {
        0
    };
    let mut chunk = vec![0; usize::try_from(size - start).unwrap_or(STEP).min(STEP)];
    file.read_exact_at(&mut chunk, start)?;
    let mut reader = Reader::work_only(format, subagent);
    if start > 0 && format == Format::Codex {
        let mut first = Vec::new();
        BufReader::new(&file)
            .take(MAX_LINE as u64)
            .read_until(b'\n', &mut first)?;
        reader.line(&first, found);
    }
    // The ends of the last whole line, and of the last one that left no call
    // unanswered: a new reader can only start after that one.
    let (mut whole, mut settled) = (0, 0);
    for newline in memchr::memchr_iter(b'\n', &chunk) {
        let line = &chunk[whole..newline];
        if line.len() <= MAX_LINE {
            reader.line(line, found);
        }
        whole = newline + 1;
        if reader.settled() {
            settled = whole;
        }
    }
    let read = match whole {
        // The middle of a line that is too long anyway.
        0 if chunk.len() == STEP => chunk.len(),
        whole if chunk.len() - settled > UNANSWERED => whole,
        _ => settled,
    };
    let read_to = start + read as u64;
    Ok(Some(Step {
        position: Position {
            read_to,
            before: before(&file, read_to)?,
        },
        read,
        more: start + (chunk.len() as u64) < size,
        threads: reader.take_threads(),
    }))
}

/// A hash of what stands just before `position`, and nothing at the start.
fn before(file: &File, position: u64) -> io::Result<Vec<u8>> {
    if position == 0 {
        return Ok(Vec::new());
    }
    let start = position.saturating_sub(BEFORE as u64);
    let mut bytes = vec![0; (position - start) as usize];
    file.read_exact_at(&mut bytes, start)?;
    Ok(blake3::hash(&bytes).as_bytes().to_vec())
}
